//! Finnish Meteorological Institute (FMI) single-station ODIM HDF5 polar
//! volumes (`PolarFamily`).
//!
//! Fetches completed DBZH volumes from FMI's public S3 bucket using bounded,
//! ETag-pinned HTTP Range requests and decodes the lowest elevation cut with
//! the pure-Rust `hdf5-reader` crate. Unselected stations perform no network
//! requests or decoding.

use crate::{
    live,
    protocol::{AdapterTarget, Coverage, Family, GeoPoint, ProductClass, Selection, Station},
    source::Candidate,
    sweep::{Ray, Sweep},
};
use chrono::{NaiveDate, NaiveDateTime, SecondsFormat, TimeDelta, Utc};
use hdf5_reader::{
    BlockCacheStorage, ByteOrder, Datatype, Hdf5File, OpenOptions, Storage, StorageBuffer,
    error::{Error as HdfError, Result as HdfResult},
};
use reqwest::{Client, StatusCode, Url, redirect};
use std::{
    collections::HashSet,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::mpsc::Sender,
    task::{JoinHandle, spawn_blocking},
    time::{sleep, timeout},
};
use xml::reader::{EventReader, XmlEvent};

pub const ID: &str = "fmi";
pub const NAME: &str = "FMI Radar";
pub const ATTRIBUTION: &str = "FMI (CC BY 4.0)";
pub const BUCKET: &str = "fmi-opendata-radar-volume-hdf5";
pub const HOST: &str = "https://fmi-opendata-radar-volume-hdf5.s3-eu-west-1.amazonaws.com";
/// Nominal lowest-elevation DBZH range across FMI's 12 C-band radars
/// (500 bins × 500 m = 250 km).
pub const FMI_RADIUS_KM: f64 = 250.0;

/// Half-dBZ moment encoding matching NEXRAD Level II reflectivity
/// (`dbz = (code - 66.0) / 2.0`, covering -32.0 to +94.5 dBZ in codes 2..=255).
pub const DBZH_SCALE: f32 = 2.0;
pub const DBZH_OFFSET: f32 = 66.0;

const USER_AGENT: &str = concat!("omastorm/", env!("CARGO_PKG_VERSION"));
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_BODY_MAX: usize = 2 << 20;
const LIST_PAGES_MAX: usize = 4;

/// Bounded HTTP Range budgets per volume decode (a real 27 MiB FMI PVOL
/// lowest-cut DBZH read takes ~11 range requests and ~650 KiB).
const RANGE_BLOCK_BYTES: usize = 64 * 1024;
const RANGE_CACHE_BLOCKS: usize = 32;
const MAX_RANGE_REQUESTS: usize = 64;
const MAX_RANGE_BYTES: u64 = 8 << 20;
const MAX_SINGLE_RANGE: usize = 2 << 20;
const MAX_VOLUME_BYTES: u64 = 128 << 20;

/// Bounded HDF5 structural limits passed to `hdf5-reader`.
const MAX_HDF5_CHUNK_BYTES: usize = 4 << 20;
const MAX_HDF5_READ_BYTES: usize = 4 << 20;
const MAX_HDF5_HEADER_BYTES: usize = 1 << 20;

/// Reasonable ODIM polar sweep geometry bounds.
const MAX_RAYS: usize = 2048;
const MAX_BINS: usize = 4096;

/// Live polling and backfill cadence (FMI publishes completed volumes every 5 min).
const IDLE: Duration = Duration::from_secs(30);
const BACK_OFF: Duration = Duration::from_secs(5);
const MAX_BACK_OFF: Duration = Duration::from_secs(60);
const OFFLINE_AFTER: u32 = 2;
const BACKFILL_DELAY: Duration = Duration::from_secs(3);
const BACKFILL_VOLUMES: usize = 12;
const LOOKBACK_MINUTES: i64 = 120;
const FUTURE_SLACK: TimeDelta = TimeDelta::minutes(15);

static HTTP: LazyLock<Client> = LazyLock::new(|| build_client(HOST));

fn build_client(base_url: &str) -> Client {
    let origin = Url::parse(base_url).ok().map(|u| u.origin());
    let policy = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 3 {
            return attempt.error("too many redirects");
        }
        if let Some(ref allowed) = origin
            && attempt.url().origin() != *allowed
        {
            return attempt.error("redirect left the FMI store origin");
        }
        attempt.follow()
    });
    Client::builder()
        .user_agent(USER_AGENT)
        .redirect(policy)
        .build()
        .expect("reqwest rustls client")
}

fn live_log(site: &str, message: impl std::fmt::Display) {
    eprintln!(
        "{} Live {site}: {message}",
        Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
    );
}

/// PolarFamily FMI: twelve Finnish C-band Doppler radars publishing open
/// ODIM HDF5 polar volumes under CC BY 4.0.
pub struct Fmi {
    pub id: &'static str,
    pub name: &'static str,
    pub attribution: &'static str,
    pub sites: Vec<Station>,
}

impl Fmi {
    pub fn new() -> Self {
        let table: crate::protocol::SiteTable =
            serde_json::from_str(include_str!("../data/fmi-sites.json")).unwrap();
        let sites = table
            .sites
            .into_iter()
            .map(|mut s| {
                s.source_id = ID.into();
                s.coverage = Coverage::Circle {
                    lat: None,
                    lon: None,
                    radius_km: FMI_RADIUS_KM,
                };
                s
            })
            .collect();
        Self {
            id: ID,
            name: NAME,
            attribution: ATTRIBUTION,
            sites,
        }
    }

    pub fn site_candidates(&self) -> Vec<Candidate> {
        self.sites
            .iter()
            .filter(|site| !site.testbed)
            .map(|site| Candidate {
                selection: Selection {
                    source_id: self.id.to_owned(),
                    target: AdapterTarget::Site {
                        site_id: site.id.clone(),
                    },
                },
                family: Family::Polar,
                product: ProductClass::Reflectivity,
                priority: 0,
                coverage: site.coverage.clone(),
                dish: Some(GeoPoint {
                    lat: site.lat,
                    lon: site.lon,
                }),
            })
            .collect()
    }

    pub fn hello_sites(&self) -> Vec<Station> {
        self.sites.clone()
    }

    pub fn station(&self, id: &str) -> Option<&Station> {
        self.sites.iter().find(|s| s.id == id)
    }

    pub fn poll(
        &self,
        target: &AdapterTarget,
        events: Sender<live::Event>,
        cached: Vec<i64>,
        skip_known: bool,
    ) -> Option<JoinHandle<()>> {
        match target {
            AdapterTarget::Site { site_id } if self.station(site_id).is_some() => {
                let base_url = std::env::var("OMASTORM_FMI_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| HOST.to_owned());
                Some(tokio::spawn(poll_site(
                    base_url,
                    site_id.clone(),
                    events,
                    cached,
                    skip_known,
                )))
            }
            _ => None,
        }
    }
}

/// One listed FMI PVOL object in S3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeEntry {
    pub key: String,
    pub etag: String,
    pub size: u64,
    pub stamp_ms: i64,
}

/// Parse `{YYYYMMDDHHMM}_{site}_PVOL.h5` from an S3 key for `site_lower`.
pub fn parse_volume_key(key: &str, site_lower: &str) -> Option<i64> {
    let filename = key.rsplit('/').next()?;
    let suffix = format!("_{site_lower}_PVOL.h5");
    let stem = filename.strip_suffix(&suffix)?;
    if stem.len() != 12 || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let dt = NaiveDateTime::parse_from_str(stem, "%Y%m%d%H%M").ok()?;
    Some(dt.and_utc().timestamp_millis())
}

/// Parse one page of S3 ListObjectsV2 XML into `(entries, next_continuation_token)`.
pub fn parse_s3_listing(
    xml_bytes: &[u8],
    site_lower: &str,
) -> Result<(Vec<VolumeEntry>, Option<String>), String> {
    let parser = EventReader::new(xml_bytes);
    let mut entries = Vec::new();
    let mut next_token: Option<String> = None;
    let mut in_contents = false;
    let mut tag = String::new();
    let mut key = String::new();
    let mut etag = String::new();
    let mut size: u64 = 0;

    for event in parser {
        match event.map_err(|e| format!("parsing S3 listing XML: {e}"))? {
            XmlEvent::StartElement { name, .. } => {
                tag = name.local_name;
                if tag == "Contents" {
                    in_contents = true;
                    key.clear();
                    etag.clear();
                    size = 0;
                }
            }
            XmlEvent::Characters(text) => {
                if in_contents {
                    match tag.as_str() {
                        "Key" => key.push_str(&text),
                        "ETag" => etag.push_str(&text),
                        "Size" => {
                            if let Ok(v) = text.trim().parse::<u64>() {
                                size = v;
                            }
                        }
                        _ => {}
                    }
                } else if tag == "NextContinuationToken" {
                    next_token.get_or_insert_with(String::new).push_str(&text);
                }
            }
            XmlEvent::EndElement { name } => {
                if name.local_name == "Contents" && in_contents {
                    in_contents = false;
                    if let Some(stamp_ms) = parse_volume_key(&key, site_lower)
                        && size > 0
                        && size <= MAX_VOLUME_BYTES
                    {
                        entries.push(VolumeEntry {
                            key: key.clone(),
                            etag: etag.trim().to_owned(),
                            size,
                            stamp_ms,
                        });
                    }
                }
                tag.clear();
            }
            _ => {}
        }
    }
    Ok((entries, next_token.filter(|t| !t.is_empty())))
}

/// Bounded HTTP body reader so a misbehaving server cannot exceed `limit`.
async fn read_bounded(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    if let Some(len) = response.content_length()
        && len > limit as u64
    {
        return Err(format!("response body {len} exceeds {limit}-byte cap"));
    }
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("reading response body: {e}"))?
    {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(format!("response body exceeded {limit}-byte cap"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// List FMI PVOL objects for `site_lower` across the UTC day(s) overlapping
/// `[since, now + FUTURE_SLACK]`, sorted oldest-to-newest.
pub async fn list_volumes(
    client: &Client,
    base_url: &str,
    site_lower: &str,
    since: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
) -> Result<Vec<VolumeEntry>, String> {
    let base = base_url.trim_end_matches('/');
    let mut days = vec![since.date_naive()];
    let today = now.date_naive();
    if today != days[0] {
        days.push(today);
    }
    let since_ms = since.timestamp_millis();
    let max_ms = (now + FUTURE_SLACK).timestamp_millis();
    let mut all = Vec::new();

    for day in days {
        let prefix = format!("{}/{site_lower}/", day.format("%Y/%m/%d"));
        let start_after = if day == since.date_naive() {
            Some(format!(
                "{prefix}{}_{site_lower}_PVOL.h5",
                (since - TimeDelta::minutes(1)).format("%Y%m%d%H%M")
            ))
        } else {
            None
        };
        let mut token: Option<String> = None;
        for _ in 0..LIST_PAGES_MAX {
            let mut url = Url::parse(&format!("{base}/"))
                .map_err(|e| format!("invalid FMI base URL: {e}"))?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("list-type", "2");
                q.append_pair("prefix", &prefix);
                q.append_pair("max-keys", "1000");
                if let Some(ref sa) = start_after
                    && token.is_none()
                {
                    q.append_pair("start-after", sa);
                }
                if let Some(ref t) = token {
                    q.append_pair("continuation-token", t);
                }
            }
            let resp = timeout(LIST_TIMEOUT, client.get(url).send())
                .await
                .map_err(|_| "FMI listing timed out".to_owned())?
                .map_err(|e| format!("FMI listing failed: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("FMI listing returned HTTP {}", resp.status()));
            }
            let body = timeout(LIST_TIMEOUT, read_bounded(resp, LIST_BODY_MAX))
                .await
                .map_err(|_| "FMI listing body timed out".to_owned())??;
            let (page, next) = parse_s3_listing(&body, site_lower)?;
            all.extend(
                page.into_iter()
                    .filter(|e| e.stamp_ms >= since_ms && e.stamp_ms <= max_ms),
            );
            match next {
                Some(t) => token = Some(t),
                None => break,
            }
        }
    }
    all.sort_by_key(|e| e.stamp_ms);
    all.dedup_by(|a, b| a.key == b.key);
    Ok(all)
}

/// Bounded, ETag-pinned HTTP Range storage for `hdf5-reader`.
pub struct HttpRangeStorage {
    client: Client,
    url: Url,
    len: u64,
    etag: String,
    handle: Handle,
    requests: AtomicUsize,
    bytes_read: AtomicU64,
    max_requests: usize,
    max_bytes: u64,
}

impl HttpRangeStorage {
    pub fn new(
        client: Client,
        url: Url,
        len: u64,
        etag: String,
        handle: Handle,
    ) -> Result<Self, String> {
        if len == 0 || len > MAX_VOLUME_BYTES {
            return Err(format!(
                "volume length {len} outside 1..={MAX_VOLUME_BYTES}"
            ));
        }
        Ok(Self {
            client,
            url,
            len,
            etag,
            handle,
            requests: AtomicUsize::new(0),
            bytes_read: AtomicU64::new(0),
            max_requests: MAX_RANGE_REQUESTS,
            max_bytes: MAX_RANGE_BYTES,
        })
    }

    #[cfg(test)]
    fn with_limits(mut self, max_requests: usize, max_bytes: u64) -> Self {
        self.max_requests = max_requests;
        self.max_bytes = max_bytes;
        self
    }

    pub fn stats(&self) -> (usize, u64) {
        (
            self.requests.load(Ordering::Relaxed),
            self.bytes_read.load(Ordering::Relaxed),
        )
    }

    async fn fetch_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        let end = offset
            .checked_add(len as u64 - 1)
            .ok_or_else(|| "range offset overflow".to_owned())?;
        if end >= self.len {
            return Err(format!(
                "range {offset}-{end} exceeds volume length {}",
                self.len
            ));
        }
        let mut req = self
            .client
            .get(self.url.clone())
            .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"));
        if !self.etag.is_empty() {
            req = req.header(reqwest::header::IF_MATCH, &self.etag);
        }
        let resp = timeout(REQUEST_TIMEOUT, req.send())
            .await
            .map_err(|_| format!("range {offset}-{end} timed out"))?
            .map_err(|e| format!("range {offset}-{end} failed: {e}"))?;
        let status = resp.status();
        if status == StatusCode::PRECONDITION_FAILED {
            return Err("ETag changed while reading FMI volume (HTTP 412)".into());
        }
        let acceptable = status == StatusCode::PARTIAL_CONTENT
            || (status == StatusCode::OK && offset == 0 && len as u64 == self.len);
        if !acceptable {
            return Err(format!(
                "range {offset}-{end} returned unexpected HTTP {status}"
            ));
        }
        if status == StatusCode::PARTIAL_CONTENT
            && let Some(cr) = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
        {
            let expected_prefix = format!("bytes {offset}-{end}/");
            if !cr.starts_with(&expected_prefix) {
                return Err(format!(
                    "unexpected Content-Range {cr:?} for {offset}-{end}"
                ));
            }
        }
        let body = timeout(REQUEST_TIMEOUT, read_bounded(resp, len))
            .await
            .map_err(|_| format!("range {offset}-{end} body timed out"))??;
        if body.len() != len {
            return Err(format!(
                "range {offset}-{end} returned {} bytes, expected {len}",
                body.len()
            ));
        }
        Ok(body)
    }
}

impl Storage for HttpRangeStorage {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_range(&self, offset: u64, len: usize) -> HdfResult<StorageBuffer> {
        if len == 0 {
            return Ok(StorageBuffer::from_vec(Vec::new()));
        }
        if len > MAX_SINGLE_RANGE {
            return Err(HdfError::InvalidData(format!(
                "single range {len} exceeds {MAX_SINGLE_RANGE}-byte cap"
            )));
        }
        let req_num = self.requests.fetch_add(1, Ordering::Relaxed) + 1;
        if req_num > self.max_requests {
            return Err(HdfError::InvalidData(format!(
                "range request count exceeded cap of {}",
                self.max_requests
            )));
        }
        let prev_bytes = self.bytes_read.fetch_add(len as u64, Ordering::Relaxed);
        if prev_bytes.saturating_add(len as u64) > self.max_bytes {
            return Err(HdfError::InvalidData(format!(
                "total range bytes exceeded cap of {}",
                self.max_bytes
            )));
        }
        let body = self
            .handle
            .block_on(self.fetch_range(offset, len))
            .map_err(HdfError::InvalidData)?;
        Ok(StorageBuffer::from_vec(body))
    }
}

/// Circular midpoint of `[start, stop]` in degrees `[0, 360)`.
fn circular_midpoint_deg(start: f64, stop: f64) -> f32 {
    let s = start.rem_euclid(360.0);
    let e = stop.rem_euclid(360.0);
    let mut diff = (e - s).rem_euclid(360.0);
    if diff > 180.0 {
        diff -= 360.0;
    }
    (s + diff * 0.5).rem_euclid(360.0) as f32
}

/// Parse ODIM `YYYYMMDD` + `HHMMSS` UTC date/time strings into Unix ms.
fn parse_odim_timestamp(date: &str, time: &str) -> Option<i64> {
    let d = NaiveDate::parse_from_str(date.trim(), "%Y%m%d").ok()?;
    let t = time.trim();
    if t.len() < 6 || !t.as_bytes()[..6].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let dt = NaiveDateTime::parse_from_str(
        &format!("{} {}", d.format("%Y%m%d"), &t[..6]),
        "%Y%m%d %H%M%S",
    )
    .ok()?;
    Some(dt.and_utc().timestamp_millis())
}

fn attr_string(group: &hdf5_reader::group::Group, name: &str) -> Option<String> {
    group
        .attribute(name)
        .ok()
        .and_then(|a| a.read_string().ok())
        .map(|s| s.trim_end_matches('\0').trim().to_owned())
}

fn attr_f64(group: &hdf5_reader::group::Group, name: &str) -> Option<f64> {
    let attr = group.attribute(name).ok()?;
    if let Ok(v) = attr.read_scalar::<f64>() {
        return Some(v);
    }
    if let Ok(v) = attr.read_scalar::<f32>() {
        return Some(f64::from(v));
    }
    if let Ok(v) = attr.read_scalar::<i64>() {
        return Some(v as f64);
    }
    if let Ok(v) = attr.read_scalar::<u64>() {
        return Some(v as f64);
    }
    if let Ok(v) = attr.read_scalar::<i32>() {
        return Some(f64::from(v));
    }
    if let Ok(v) = attr.read_scalar::<u32>() {
        return Some(f64::from(v));
    }
    None
}

fn attr_usize(group: &hdf5_reader::group::Group, name: &str) -> Option<usize> {
    let v = attr_f64(group, name)?;
    if !v.is_finite() || v < 0.0 || v > usize::MAX as f64 {
        return None;
    }
    Some(v.round() as usize)
}

/// Convert one raw ODIM DBZH sample into a Level II half-dBZ moment code.
/// `nodata` and `undetect` map to `0` (`BELOW_THRESHOLD`); measured values
/// map to `2..=255` with `scale = 2.0, offset = 66.0`.
pub fn encode_dbzh_code(
    raw: f64,
    gain: f64,
    offset: f64,
    nodata: Option<f64>,
    undetect: Option<f64>,
) -> u8 {
    if nodata.is_some_and(|n| (raw - n).abs() < 0.5)
        || undetect.is_some_and(|u| (raw - u).abs() < 0.5)
    {
        return 0;
    }
    let dbz = raw * gain + offset;
    if !dbz.is_finite() {
        return 0;
    }
    (dbz * f64::from(DBZH_SCALE) + f64::from(DBZH_OFFSET))
        .round()
        .clamp(2.0, 255.0) as u8
}

/// Decode the lowest-elevation DBZH sweep from an ODIM HDF5 polar volume.
pub fn decode_odim_dbzh(storage: Arc<dyn Storage>) -> Result<Sweep, String> {
    let opts = OpenOptions {
        chunk_cache_bytes: MAX_HDF5_CHUNK_BYTES,
        max_chunk_bytes: MAX_HDF5_CHUNK_BYTES,
        max_read_bytes: MAX_HDF5_READ_BYTES,
        max_object_header_bytes: MAX_HDF5_HEADER_BYTES,
        ..OpenOptions::default()
    };

    let file = Hdf5File::from_storage_with_options(storage, opts)
        .map_err(|e| format!("opening ODIM HDF5: {e}"))?;
    let root = file
        .root_group()
        .map_err(|e| format!("reading HDF5 root group: {e}"))?;

    let root_what = root.group("what").ok();
    if let Some(ref what) = root_what
        && let Some(obj) = attr_string(what, "object")
        && obj != "PVOL"
        && obj != "SCAN"
    {
        return Err(format!("unexpected ODIM object {obj:?}; expected PVOL"));
    }

    // Collect candidate (dataset_index, elangle, data_index, dataset_group, data_group).
    let mut dataset_nums: Vec<(u32, String)> = root
        .groups()
        .map_err(|e| format!("listing root groups: {e}"))?
        .into_iter()
        .filter_map(|g| {
            let name = g.name().rsplit('/').next()?.to_owned();
            let n = name.strip_prefix("dataset")?.parse::<u32>().ok()?;
            Some((n, name))
        })
        .collect();
    dataset_nums.sort_by_key(|(n, _)| *n);

    let mut chosen: Option<(f64, u32, String, String)> = None;
    for (ds_num, ds_name) in &dataset_nums {
        let Ok(ds_group) = root.group(ds_name) else {
            continue;
        };
        if let Ok(what) = ds_group.group("what")
            && let Some(product) = attr_string(&what, "product")
            && product != "SCAN"
        {
            continue;
        }
        let Ok(where_g) = ds_group.group("where") else {
            continue;
        };
        let Some(elangle) = attr_f64(&where_g, "elangle") else {
            continue;
        };
        if !elangle.is_finite() || !(-5.0..=90.0).contains(&elangle) {
            continue;
        }
        let Ok(children) = ds_group.groups() else {
            continue;
        };
        let mut data_nums: Vec<(u32, String)> = children
            .into_iter()
            .filter_map(|g| {
                let name = g.name().rsplit('/').next()?.to_owned();
                let m = name.strip_prefix("data")?.parse::<u32>().ok()?;
                Some((m, name))
            })
            .collect();
        data_nums.sort_by_key(|(m, _)| *m);

        let mut dbzh_name = None;
        for (_, dname) in data_nums {
            if let Ok(dg) = ds_group.group(&dname)
                && let Ok(dw) = dg.group("what")
                && attr_string(&dw, "quantity").as_deref() == Some("DBZH")
            {
                dbzh_name = Some(dname);
                break;
            }
        }
        let Some(dname) = dbzh_name else {
            continue;
        };
        let replace = match &chosen {
            None => true,
            Some((best_el, best_num, _, _)) => {
                elangle < *best_el || ((elangle - *best_el).abs() < 1e-6 && *ds_num < *best_num)
            }
        };
        if replace {
            chosen = Some((elangle, *ds_num, ds_name.clone(), dname));
        }
    }

    let (elangle, _, ds_name, data_name) =
        chosen.ok_or_else(|| "ODIM volume holds no DBZH scan dataset".to_owned())?;

    let ds_group = root
        .group(&ds_name)
        .map_err(|e| format!("opening /{ds_name}: {e}"))?;
    let where_g = ds_group
        .group("where")
        .map_err(|e| format!("opening /{ds_name}/where: {e}"))?;
    let nrays = attr_usize(&where_g, "nrays")
        .filter(|&n| (1..=MAX_RAYS).contains(&n))
        .ok_or_else(|| format!("/{ds_name}/where@nrays missing or out of bounds"))?;
    let nbins = attr_usize(&where_g, "nbins")
        .filter(|&n| (1..=MAX_BINS).contains(&n))
        .ok_or_else(|| format!("/{ds_name}/where@nbins missing or out of bounds"))?;
    let rscale = attr_f64(&where_g, "rscale")
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 50_000.0)
        .ok_or_else(|| format!("/{ds_name}/where@rscale missing or invalid"))?;
    let rstart = attr_f64(&where_g, "rstart")
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 500.0)
        .unwrap_or(0.0);

    // ODIM rstart is the leading edge of bin 0 in km; omastorm's first_gate_m
    // is the center of bin 0 in meters (`ui/shaders/radar.frag`).
    let first_gate_m = (rstart * 1000.0 + rscale * 0.5).round() as u32;
    let gate_spacing_m = rscale.round().max(1.0) as u32;

    let ds_what = ds_group.group("what").ok();
    let root_ms = root_what.as_ref().and_then(|w| {
        let d = attr_string(w, "date")?;
        let t = attr_string(w, "time")?;
        parse_odim_timestamp(&d, &t)
    });
    let start_ms = ds_what
        .as_ref()
        .and_then(|w| {
            let d = attr_string(w, "startdate")?;
            let t = attr_string(w, "starttime")?;
            parse_odim_timestamp(&d, &t)
        })
        .or(root_ms)
        .ok_or_else(|| "ODIM volume carries no valid scan timestamp".to_owned())?;
    let end_ms = ds_what
        .as_ref()
        .and_then(|w| {
            let d = attr_string(w, "enddate")?;
            let t = attr_string(w, "endtime")?;
            parse_odim_timestamp(&d, &t)
        })
        .filter(|&e| e >= start_ms)
        .unwrap_or(start_ms);

    let azimuths: Vec<f32> = ds_group
        .group("how")
        .ok()
        .and_then(|how| {
            let starts = how.attribute("startazA").ok()?.read_1d::<f64>().ok()?;
            let stops = how.attribute("stopazA").ok()?.read_1d::<f64>().ok()?;
            if starts.len() != nrays || stops.len() != nrays {
                return None;
            }
            if !starts.iter().all(|v| v.is_finite()) || !stops.iter().all(|v| v.is_finite()) {
                return None;
            }
            Some(
                starts
                    .iter()
                    .zip(stops.iter())
                    .map(|(&s, &e)| circular_midpoint_deg(s, e))
                    .collect(),
            )
        })
        .unwrap_or_else(|| {
            (0..nrays)
                .map(|i| ((i as f64 + 0.5) * 360.0 / nrays as f64) as f32)
                .collect()
        });

    let data_group = ds_group
        .group(&data_name)
        .map_err(|e| format!("opening /{ds_name}/{data_name}: {e}"))?;
    let data_what = data_group
        .group("what")
        .map_err(|e| format!("opening /{ds_name}/{data_name}/what: {e}"))?;
    let gain = attr_f64(&data_what, "gain")
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0);
    let offset = attr_f64(&data_what, "offset")
        .filter(|v| v.is_finite())
        .unwrap_or(0.0);
    let nodata = attr_f64(&data_what, "nodata").filter(|v| v.is_finite());
    let undetect = attr_f64(&data_what, "undetect").filter(|v| v.is_finite());

    let dataset = data_group
        .dataset("data")
        .map_err(|e| format!("opening /{ds_name}/{data_name}/data: {e}"))?;
    let shape = dataset.shape();
    if shape != [nrays as u64, nbins as u64] {
        return Err(format!(
            "DBZH dataset shape {shape:?} does not match [{nrays}, {nbins}]"
        ));
    }

    let (word_size, byte_order) = match dataset.dtype() {
        Datatype::FixedPoint {
            size: 1,
            signed: false,
            byte_order,
        } => (1usize, *byte_order),
        Datatype::FixedPoint {
            size: 2,
            signed: false,
            byte_order,
        } => (2usize, *byte_order),
        other => {
            return Err(format!(
                "unsupported DBZH datatype {other:?}; expected unsigned 8- or 16-bit integer"
            ));
        }
    };

    let raw_bytes = dataset
        .read_raw_bytes()
        .map_err(|e| format!("reading DBZH data: {e}"))?;
    let expected_bytes = nrays
        .checked_mul(nbins)
        .and_then(|n| n.checked_mul(word_size))
        .ok_or_else(|| "DBZH byte size overflow".to_owned())?;
    if raw_bytes.len() != expected_bytes {
        return Err(format!(
            "DBZH raw byte length {} does not match expected {expected_bytes}",
            raw_bytes.len()
        ));
    }

    let span_ms = end_ms.saturating_sub(start_ms);
    let mut rays = Vec::with_capacity(nrays);
    for (r, &azimuth_deg) in azimuths.iter().enumerate() {
        let mut codes = Vec::with_capacity(nbins);
        let row_start = r * nbins * word_size;
        if word_size == 1 {
            for &b in &raw_bytes[row_start..row_start + nbins] {
                codes.push(encode_dbzh_code(
                    f64::from(b),
                    gain,
                    offset,
                    nodata,
                    undetect,
                ));
            }
        } else {
            for &chunk in raw_bytes[row_start..row_start + nbins * 2]
                .as_chunks::<2>()
                .0
            {
                let raw = match byte_order {
                    ByteOrder::LittleEndian => u16::from_le_bytes(chunk),
                    ByteOrder::BigEndian => u16::from_be_bytes(chunk),
                };
                codes.push(encode_dbzh_code(
                    f64::from(raw),
                    gain,
                    offset,
                    nodata,
                    undetect,
                ));
            }
        }
        let time_ms = if nrays > 1 {
            start_ms + (span_ms * r as i64) / (nrays as i64 - 1)
        } else {
            start_ms
        };
        rays.push(Ray {
            azimuth_deg,
            elevation_deg: elangle as f32,
            time_ms,
            codes,
        });
    }
    rays.sort_by(|a, b| a.azimuth_deg.total_cmp(&b.azimuth_deg));

    Ok(Sweep {
        rays,
        start_ms,
        end_ms,
        gates: nbins as u16,
        first_gate_m,
        gate_spacing_m,
        scale: DBZH_SCALE,
        offset: DBZH_OFFSET,
    })
}

async fn fetch_and_decode(
    client: Client,
    base_url: &str,
    entry: &VolumeEntry,
) -> Result<(Sweep, usize, u64), String> {
    let key = entry.key.trim_start_matches('/');
    let url = Url::parse(&format!("{}/{key}", base_url.trim_end_matches('/')))
        .map_err(|e| format!("building FMI volume URL: {e}"))?;
    let handle = Handle::current();
    let raw = Arc::new(HttpRangeStorage::new(
        client,
        url,
        entry.size,
        entry.etag.clone(),
        handle,
    )?);
    let cached = Arc::new(BlockCacheStorage::new(
        raw.clone(),
        RANGE_BLOCK_BYTES,
        RANGE_CACHE_BLOCKS,
    ));
    let sweep = spawn_blocking(move || decode_odim_dbzh(cached))
        .await
        .map_err(|e| format!("FMI decode task failed: {e}"))??;
    let (reqs, bytes) = raw.stats();
    Ok((sweep, reqs, bytes))
}

async fn poll_site(
    base_url: String,
    site: String,
    events: Sender<live::Event>,
    cached: Vec<i64>,
    skip_known: bool,
) {
    let client = if base_url == HOST {
        HTTP.clone()
    } else {
        build_client(&base_url)
    };
    let site_lower = site.to_ascii_lowercase();
    let mut known: HashSet<i64> = cached.into_iter().collect();
    let mut published_ms: Option<i64> = if skip_known {
        known.iter().copied().max()
    } else {
        None
    };
    let mut backfilled = false;
    let mut failures: u32 = 0;
    let mut backoff = BACK_OFF;

    loop {
        let now = Utc::now();
        let since = now - TimeDelta::minutes(LOOKBACK_MINUTES);
        match list_volumes(&client, &base_url, &site_lower, since, now).await {
            Ok(volumes) => {
                let Some(newest) = volumes.last().cloned() else {
                    failures = 0;
                    backoff = BACK_OFF;
                    if events
                        .send(live::Event::Silent {
                            site: site.clone(),
                            reason: "no recent FMI volumes in bucket".into(),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    sleep(IDLE).await;
                    continue;
                };

                let needs_newest = published_ms.is_none_or(|p| newest.stamp_ms > p);
                if needs_newest {
                    match fetch_and_decode(client.clone(), &base_url, &newest).await {
                        Ok((sweep, reqs, bytes)) => {
                            failures = 0;
                            backoff = BACK_OFF;
                            published_ms = Some(newest.stamp_ms);
                            known.insert(sweep.start_ms);
                            known.insert(newest.stamp_ms);
                            live_log(
                                &site,
                                format!(
                                    "decoded {} ({reqs} ranges, {} KiB)",
                                    newest.key,
                                    bytes / 1024
                                ),
                            );
                            if events
                                .send(live::Event::Sweep {
                                    site: site.clone(),
                                    sweep,
                                    complete: true,
                                    provenance: format!("s3://{BUCKET}/{}", newest.key),
                                })
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        Err(reason) => {
                            failures += 1;
                            live_log(&site, &reason);
                            if failures >= OFFLINE_AFTER
                                && events
                                    .send(live::Event::Offline {
                                        site: site.clone(),
                                        reason,
                                    })
                                    .await
                                    .is_err()
                            {
                                return;
                            }
                            sleep(backoff).await;
                            backoff = (backoff * 2).min(MAX_BACK_OFF);
                            continue;
                        }
                    }
                } else {
                    failures = 0;
                    backoff = BACK_OFF;
                }

                if !backfilled && volumes.len() > 1 {
                    backfilled = true;
                    sleep(BACKFILL_DELAY).await;
                    for entry in volumes.iter().rev().skip(1).take(BACKFILL_VOLUMES) {
                        if known.contains(&entry.stamp_ms) {
                            continue;
                        }
                        match fetch_and_decode(client.clone(), &base_url, entry).await {
                            Ok((sweep, _, _)) => {
                                if known.contains(&sweep.start_ms) {
                                    continue;
                                }
                                known.insert(sweep.start_ms);
                                known.insert(entry.stamp_ms);
                                if events
                                    .send(live::Event::Backfill {
                                        site: site.clone(),
                                        sweep,
                                        provenance: format!("s3://{BUCKET}/{}", entry.key),
                                    })
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(reason) => {
                                live_log(&site, format!("backfill {}: {reason}", entry.key));
                            }
                        }
                    }
                }

                sleep(IDLE).await;
            }
            Err(reason) => {
                failures += 1;
                live_log(&site, &reason);
                if failures >= OFFLINE_AFTER
                    && events
                        .send(live::Event::Offline {
                            site: site.clone(),
                            reason,
                        })
                        .await
                        .is_err()
                {
                    return;
                }
                sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACK_OFF);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Coverage, Family, GeoPoint, Kind, ProductClass, Selection};
    use crate::source::SourceRegistry;
    use hdf5_reader::BytesStorage;
    use hdf5_writer::{AttributeBuilder, DatasetBuilder, Hdf5Builder, WriteOptions};
    use std::collections::HashSet;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    fn synthetic_odim_pvol_u16() -> Vec<u8> {
        // Two scans: dataset1 at 1.5° and dataset2 at 0.3° (lowest).
        // dataset2 has VRAD in data1 and DBZH in data2.
        // 4 rays x 6 gates:
        //   ray 0 (start 359°, stop 1° -> mid 0°): [undetect(0), nodata(65535), 20 dBZ, 35 dBZ, -10 dBZ, 0 dBZ]
        //   ray 1 (start 89°, stop 91° -> mid 90°): all 10 dBZ
        //   ray 2 (start 179°, stop 181° -> mid 180°): all undetect
        //   ray 3 (start 269°, stop 271° -> mid 270°): all 45 dBZ
        let raw_dbz = |dbz: f64| -> u16 { ((dbz + 327.68) / 0.01).round() as u16 };
        let high_scan: Vec<u16> = vec![raw_dbz(50.0); 4 * 6];
        let vrad: Vec<u16> = vec![1000; 4 * 6];
        let low_dbzh: Vec<u16> = vec![
            0,
            65535,
            raw_dbz(20.0),
            raw_dbz(35.0),
            raw_dbz(-10.0),
            raw_dbz(0.0),
            raw_dbz(10.0),
            raw_dbz(10.0),
            raw_dbz(10.0),
            raw_dbz(10.0),
            raw_dbz(10.0),
            raw_dbz(10.0),
            0,
            0,
            0,
            0,
            0,
            0,
            raw_dbz(45.0),
            raw_dbz(45.0),
            raw_dbz(45.0),
            raw_dbz(45.0),
            raw_dbz(45.0),
            raw_dbz(45.0),
        ];

        Hdf5Builder::new()
            .group_attribute("what", AttributeBuilder::fixed_string("object", "PVOL"))
            .group_attribute("what", AttributeBuilder::fixed_string("date", "20261213"))
            .group_attribute("what", AttributeBuilder::fixed_string("time", "120000"))
            // Higher elevation dataset1 (should NOT be selected)
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("elangle", 1.5_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("nrays", 4_i64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("nbins", 6_i64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("rscale", 500.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("rstart", 0.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::fixed_string("quantity", "DBZH"),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::scalar("gain", 0.01_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::scalar("offset", -327.68_f64).unwrap(),
            )
            .dataset(DatasetBuilder::typed_data("dataset1/data1/data", [4, 6], &high_scan).unwrap())
            // Lowest elevation dataset2 (SHOULD be selected, data2 = DBZH)
            .group_attribute(
                "dataset2/where",
                AttributeBuilder::scalar("elangle", 0.3_f64).unwrap(),
            )
            .group_attribute(
                "dataset2/where",
                AttributeBuilder::scalar("nrays", 4_i64).unwrap(),
            )
            .group_attribute(
                "dataset2/where",
                AttributeBuilder::scalar("nbins", 6_i64).unwrap(),
            )
            .group_attribute(
                "dataset2/where",
                AttributeBuilder::scalar("rscale", 500.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset2/where",
                AttributeBuilder::scalar("rstart", 0.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset2/what",
                AttributeBuilder::fixed_string("startdate", "20261213"),
            )
            .group_attribute(
                "dataset2/what",
                AttributeBuilder::fixed_string("starttime", "120005"),
            )
            .group_attribute(
                "dataset2/what",
                AttributeBuilder::fixed_string("enddate", "20261213"),
            )
            .group_attribute(
                "dataset2/what",
                AttributeBuilder::fixed_string("endtime", "120025"),
            )
            .group_attribute(
                "dataset2/how",
                AttributeBuilder::vector("startazA", &[359.0_f64, 89.0, 179.0, 269.0]).unwrap(),
            )
            .group_attribute(
                "dataset2/how",
                AttributeBuilder::vector("stopazA", &[1.0_f64, 91.0, 181.0, 271.0]).unwrap(),
            )
            .group_attribute(
                "dataset2/data1/what",
                AttributeBuilder::fixed_string("quantity", "VRAD"),
            )
            .dataset(DatasetBuilder::typed_data("dataset2/data1/data", [4, 6], &vrad).unwrap())
            .group_attribute(
                "dataset2/data2/what",
                AttributeBuilder::fixed_string("quantity", "DBZH"),
            )
            .group_attribute(
                "dataset2/data2/what",
                AttributeBuilder::scalar("gain", 0.01_f64).unwrap(),
            )
            .group_attribute(
                "dataset2/data2/what",
                AttributeBuilder::scalar("offset", -327.68_f64).unwrap(),
            )
            .group_attribute(
                "dataset2/data2/what",
                AttributeBuilder::scalar("nodata", 65535.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset2/data2/what",
                AttributeBuilder::scalar("undetect", 0.0_f64).unwrap(),
            )
            .dataset(
                DatasetBuilder::typed_data("dataset2/data2/data", [4, 6], &low_dbzh)
                    .unwrap()
                    .chunked([4, 6]),
            )
            .into_plan()
            .unwrap()
            .encode(WriteOptions::default())
            .unwrap()
    }

    fn synthetic_odim_pvol_u8() -> Vec<u8> {
        // 8-bit ODIM DBZH: gain=0.5, offset=-32.0, nodata=255, undetect=0
        // raw 104 -> 104*0.5 - 32 = 20.0 dBZ -> code 106
        let data: Vec<u8> = vec![0, 255, 104, 144, 0, 104];
        Hdf5Builder::new()
            .group_attribute("what", AttributeBuilder::fixed_string("object", "SCAN"))
            .group_attribute("what", AttributeBuilder::fixed_string("date", "20261213"))
            .group_attribute("what", AttributeBuilder::fixed_string("time", "121000"))
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("elangle", 0.5_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("nrays", 2_i64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("nbins", 3_i64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("rscale", 500.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("rstart", 1.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::fixed_string("quantity", "DBZH"),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::scalar("gain", 0.5_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::scalar("offset", -32.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::scalar("nodata", 255.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::scalar("undetect", 0.0_f64).unwrap(),
            )
            .dataset(DatasetBuilder::typed_data("dataset1/data1/data", [2, 3], &data).unwrap())
            .into_plan()
            .unwrap()
            .encode(WriteOptions::default())
            .unwrap()
    }

    #[test]
    fn catalog_loads_twelve_finnish_stations_with_attribution_and_coverage() {
        let registry = SourceRegistry::compiled();
        let fmi_info = registry
            .hello_sources()
            .into_iter()
            .find(|s| s.id == ID)
            .expect("fmi source registered");
        assert_eq!(fmi_info.family, Family::Polar);
        assert_eq!(fmi_info.kind, Kind::Site);
        assert_eq!(fmi_info.default_product_class, ProductClass::Reflectivity);
        assert_eq!(fmi_info.attribution, "FMI (CC BY 4.0)");

        let fmi_sites = registry.fmi.hello_sites();
        assert_eq!(fmi_sites.len(), 12);
        let expected: HashSet<&str> = [
            "FIANJ", "FIKAN", "FIKAU", "FIKES", "FIKOR", "FIKUO", "FILUO", "FINUR", "FIPET",
            "FIUTA", "FIVIH", "FIVIM",
        ]
        .into_iter()
        .collect();
        let actual: HashSet<&str> = fmi_sites.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(actual, expected);
        for site in &fmi_sites {
            assert_eq!(site.source_id, ID);
            assert_eq!(site.state, "FI");
            assert!(
                (59.0..=70.0).contains(&site.lat),
                "lat out of Finland: {}",
                site.id
            );
            assert!(
                (19.0..=32.0).contains(&site.lon),
                "lon out of Finland: {}",
                site.id
            );
            assert!(site.alt_m > 0.0);
            assert_eq!(
                site.coverage,
                Coverage::Circle {
                    lat: None,
                    lon: None,
                    radius_km: FMI_RADIUS_KM,
                }
            );
        }

        // No station ID collisions with NEXRAD.
        let all = registry.hello_sites();
        assert_eq!(all.len(), registry.nexrad.sites.len() + 12);
        let unique: HashSet<&str> = all.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(unique.len(), all.len());
    }

    #[test]
    fn covering_selection_prefers_fmi_polar_over_opera_in_finland() {
        let registry = SourceRegistry::compiled();

        // Helsinki -> FIVIH (Vihti) beats OPERA mosaic.
        let helsinki = registry
            .covering_selection(
                GeoPoint {
                    lat: 60.1699,
                    lon: 24.9384,
                },
                None,
            )
            .expect("Helsinki is covered");
        assert_eq!(helsinki.source_id, ID);
        assert_eq!(
            helsinki.target,
            AdapterTarget::Site {
                site_id: "FIVIH".into()
            }
        );

        // Rovaniemi -> FILUO (Luosto) beats OPERA mosaic.
        let rovaniemi = registry
            .covering_selection(
                GeoPoint {
                    lat: 66.5039,
                    lon: 25.7294,
                },
                None,
            )
            .expect("Rovaniemi is covered");
        assert_eq!(rovaniemi.source_id, ID);
        assert_eq!(
            rovaniemi.target,
            AdapterTarget::Site {
                site_id: "FILUO".into()
            }
        );

        // London remains on OPERA (outside all FMI circles).
        let london = registry
            .covering_selection(
                GeoPoint {
                    lat: 51.5074,
                    lon: -0.1278,
                },
                None,
            )
            .expect("London is covered");
        assert_eq!(london.source_id, "opera");

        // Polar hysteresis holds FIVIH until the new dish is meaningfully closer.
        let held = Selection {
            source_id: ID.into(),
            target: AdapterTarget::Site {
                site_id: "FIVIH".into(),
            },
        };
        let midpoint = registry
            .covering_selection(
                GeoPoint {
                    lat: 60.74,
                    lon: 25.85,
                },
                Some(&held),
            )
            .expect("midpoint is covered");
        assert_eq!(
            midpoint.target,
            AdapterTarget::Site {
                site_id: "FIVIH".into()
            }
        );

        // Moving outside all FMI circles immediately falls back to OPERA.
        let berlin = registry
            .covering_selection(
                GeoPoint {
                    lat: 52.52,
                    lon: 13.405,
                },
                Some(&held),
            )
            .expect("Berlin is covered");
        assert_eq!(berlin.source_id, "opera");
    }

    #[test]
    fn volume_key_and_s3_listing_parse_only_matching_station_pvols() {
        let ts = parse_volume_key("2026/12/13/fianj/202612130005_fianj_PVOL.h5", "fianj")
            .expect("valid key");
        assert_eq!(ts, 1_797_120_300_000);
        assert!(parse_volume_key("2026/12/13/fivih/202612130005_fivih_PVOL.h5", "fianj").is_none());
        assert!(parse_volume_key("2026/12/13/fianj/202612130005_fianj_COMP.h5", "fianj").is_none());
        assert!(parse_volume_key("2026/12/13/fianj/notadate_fianj_PVOL.h5", "fianj").is_none());

        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>tok-2</NextContinuationToken>
  <Contents>
    <Key>2026/12/13/fianj/202612130000_fianj_PVOL.h5</Key>
    <ETag>"abc"</ETag>
    <Size>1024</Size>
  </Contents>
  <Contents>
    <Key>2026/12/13/fianj/readme.txt</Key>
    <Size>12</Size>
  </Contents>
  <Contents>
    <Key>2026/12/13/fianj/202612130005_fianj_PVOL.h5</Key>
    <ETag>"def"</ETag>
    <Size>2048</Size>
  </Contents>
</ListBucketResult>"#;
        let (entries, next_token) = parse_s3_listing(xml.as_bytes(), "fianj").expect("valid XML");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].key,
            "2026/12/13/fianj/202612130000_fianj_PVOL.h5"
        );
        assert_eq!(entries[1].stamp_ms, ts);
        assert_eq!(next_token.as_deref(), Some("tok-2"));
    }

    #[test]
    fn encode_dbzh_code_maps_specials_and_physical_dbz_to_level2_codes() {
        assert_eq!(
            encode_dbzh_code(65535.0, 0.01, -327.68, Some(65535.0), Some(0.0)),
            0
        );
        assert_eq!(
            encode_dbzh_code(0.0, 0.01, -327.68, Some(65535.0), Some(0.0)),
            0
        );
        // 20.0 dBZ -> (20 * 2 + 66) = 106
        assert_eq!(
            encode_dbzh_code(34768.0, 0.01, -327.68, Some(65535.0), Some(0.0)),
            106
        );
        // -20.0 dBZ -> (-20 * 2 + 66) = 26
        assert_eq!(
            encode_dbzh_code(30768.0, 0.01, -327.68, Some(65535.0), Some(0.0)),
            26
        );
        // Very low finite dBZ clamps to 2 (lowest measured code, never 0 or 1).
        assert_eq!(
            encode_dbzh_code(1.0, 0.01, -327.68, Some(65535.0), Some(0.0)),
            2
        );
        // Very high finite dBZ clamps to 255.
        assert_eq!(
            encode_dbzh_code(60000.0, 0.01, -327.68, Some(65535.0), Some(0.0)),
            255
        );
    }

    #[test]
    fn decode_odim_dbzh_selects_lowest_elevation_and_decodes_u16_sweep() {
        let bytes = synthetic_odim_pvol_u16();
        let storage: Arc<dyn Storage> = Arc::new(BytesStorage::new(bytes));
        let sweep = decode_odim_dbzh(storage).expect("synthetic u16 ODIM decodes");

        assert_eq!(sweep.rays.len(), 4);
        assert_eq!(sweep.gates, 6);
        assert_eq!(sweep.first_gate_m, 250);
        assert_eq!(sweep.gate_spacing_m, 500);
        assert_eq!(sweep.scale, 2.0);
        assert_eq!(sweep.offset, 66.0);
        assert_eq!(sweep.start_ms, 1_797_163_205_000);
        assert_eq!(sweep.end_ms, 1_797_163_225_000);

        // Azimuths: 359..1 wraps to 0.0°, then 90°, 180°, 270°.
        assert!((sweep.rays[0].azimuth_deg - 0.0).abs() < 0.01);
        assert!((sweep.rays[1].azimuth_deg - 90.0).abs() < 0.01);
        assert!((sweep.rays[2].azimuth_deg - 180.0).abs() < 0.01);
        assert!((sweep.rays[3].azimuth_deg - 270.0).abs() < 0.01);

        // Ray 0 codes: undetect=0, nodata=0, 20 dBZ=106, 35 dBZ=136, -10 dBZ=46, 0 dBZ=66.
        assert_eq!(sweep.rays[0].codes, vec![0, 0, 106, 136, 46, 66]);
        // Ray 1 codes: 10 dBZ = 86 (proving dataset2 at 0.3° was chosen, not dataset1's 50 dBZ).
        assert_eq!(sweep.rays[1].codes, vec![86; 6]);
        // Ray 2 codes: all undetect.
        assert_eq!(sweep.rays[2].codes, vec![0; 6]);
        // Ray 3 codes: 45 dBZ = 156.
        assert_eq!(sweep.rays[3].codes, vec![156; 6]);

        // Texture and azimuth LUT encoding succeed with protocol-v2 dimensions
        // (RGBA, with one trailing blank row for unscanned azimuths).
        let lut = sweep.azimuth_lut();
        assert_eq!(lut.len(), 3600 * 4);
        let tex = sweep.texture(&[5, 20, 35, 50], 5);
        assert_eq!(tex.len(), (4 + 1) * 6 * 4);
    }

    #[test]
    fn decode_odim_dbzh_supports_u8_and_rejects_non_polar_or_oversized() {
        let bytes = synthetic_odim_pvol_u8();
        let sweep = decode_odim_dbzh(Arc::new(BytesStorage::new(bytes)))
            .expect("synthetic u8 ODIM decodes");
        assert_eq!(sweep.rays.len(), 2);
        assert_eq!(sweep.gates, 3);
        // rstart=1.0 km (1000 m) + rscale/2 (250 m) = 1250 m.
        assert_eq!(sweep.first_gate_m, 1250);
        assert_eq!(sweep.rays[0].codes, vec![0, 0, 106]);
        assert_eq!(sweep.rays[1].codes, vec![146, 0, 106]);

        // Reject COMP (grid mosaic, not polar PVOL/SCAN).
        let comp = Hdf5Builder::new()
            .group_attribute("what", AttributeBuilder::fixed_string("object", "COMP"))
            .into_plan()
            .unwrap()
            .encode(WriteOptions::default())
            .unwrap();
        let err = match decode_odim_dbzh(Arc::new(BytesStorage::new(comp))) {
            Ok(_) => panic!("expected COMP to be rejected"),
            Err(e) => e,
        };
        assert!(err.contains("expected PVOL"), "unexpected error: {err}");

        // Reject oversized nrays before allocation.
        let huge = Hdf5Builder::new()
            .group_attribute("what", AttributeBuilder::fixed_string("object", "PVOL"))
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("elangle", 0.3_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("nrays", 10_000_i64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("nbins", 500_i64).unwrap(),
            )
            .group_attribute(
                "dataset1/where",
                AttributeBuilder::scalar("rscale", 500.0_f64).unwrap(),
            )
            .group_attribute(
                "dataset1/data1/what",
                AttributeBuilder::fixed_string("quantity", "DBZH"),
            )
            .dataset(DatasetBuilder::typed_data("dataset1/data1/data", [1, 1], &[0_u16]).unwrap())
            .into_plan()
            .unwrap()
            .encode(WriteOptions::default())
            .unwrap();
        assert!(decode_odim_dbzh(Arc::new(BytesStorage::new(huge))).is_err());
    }

    async fn spawn_mock_s3(
        pvol: Vec<u8>,
        etag: &'static str,
        status_override: Option<u16>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pvol = Arc::new(pvol);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let pvol = Arc::clone(&pvol);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut lines = req.lines();
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");

                    let mut range_hdr: Option<String> = None;
                    let mut if_match: Option<String> = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("range") {
                                range_hdr = Some(v.trim().to_owned());
                            } else if k.eq_ignore_ascii_case("if-match") {
                                if_match = Some(v.trim().to_owned());
                            }
                        }
                    }

                    if path.starts_with("/?list-type=2") {
                        let body = format!(
                            r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <IsTruncated>false</IsTruncated>
  <Contents><Key>2026/12/13/fianj/202612131200_fianj_PVOL.h5</Key><ETag>{etag}</ETag><Size>{}</Size></Contents>
  <Contents><Key>2026/12/13/fianj/202612131205_fianj_PVOL.h5</Key><ETag>{etag}</ETag><Size>{}</Size></Contents>
</ListBucketResult>"#,
                            pvol.len(),
                            pvol.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }

                    if method == "HEAD" {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            pvol.len(),
                            etag
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }

                    if let Some(code) = status_override {
                        let resp = format!(
                            "HTTP/1.1 {code} Err\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }

                    if if_match.as_deref() != Some(etag) {
                        let _ = sock
                            .write_all(b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }

                    if let Some(r) =
                        range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_owned))
                    {
                        let (s, e) = r.split_once('-').unwrap();
                        let start: usize = s.parse().unwrap();
                        let end: usize = e.parse::<usize>().unwrap().min(pvol.len() - 1);
                        let slice = &pvol[start..=end];
                        let header = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                            pvol.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    }
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn range_storage_decodes_over_pinned_etag_and_enforces_caps() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let pvol = synthetic_odim_pvol_u16();
            let (base, server) = spawn_mock_s3(pvol.clone(), "\"etag-v1\"", None).await;
            let client = build_client(&base);
            let url = Url::parse(&format!(
                "{base}/2026/12/13/fianj/202612131205_fianj_PVOL.h5"
            ))
            .unwrap();

            let (storage, sweep) = {
                let storage = HttpRangeStorage::new(
                    client.clone(),
                    url.clone(),
                    pvol.len() as u64,
                    "\"etag-v1\"".into(),
                    Handle::current(),
                )
                .unwrap();
                let s = Arc::new(storage);
                let cached: Arc<dyn Storage> = Arc::new(BlockCacheStorage::new(
                    Arc::clone(&s) as Arc<dyn Storage>,
                    RANGE_BLOCK_BYTES,
                    RANGE_CACHE_BLOCKS,
                ));
                let sweep = tokio::task::spawn_blocking(move || decode_odim_dbzh(cached))
                    .await
                    .unwrap()
                    .expect("range decode succeeds");
                (s, sweep)
            };
            assert_eq!(sweep.rays.len(), 4);
            assert!(storage.requests.load(Ordering::Relaxed) >= 1);

            // Enforce request cap via with_limits.
            let capped = HttpRangeStorage::new(
                client.clone(),
                url.clone(),
                pvol.len() as u64,
                "\"etag-v1\"".into(),
                Handle::current(),
            )
            .unwrap()
            .with_limits(0, MAX_RANGE_BYTES);
            let err = tokio::task::spawn_blocking(move || capped.read_range(0, 16))
                .await
                .unwrap()
                .err()
                .expect("request limit should fail");
            assert!(
                err.to_string().contains("exceeded cap"),
                "unexpected err: {err}"
            );

            // Enforce byte cap via with_limits.
            let byte_capped = HttpRangeStorage::new(
                client.clone(),
                url.clone(),
                pvol.len() as u64,
                "\"etag-v1\"".into(),
                Handle::current(),
            )
            .unwrap()
            .with_limits(MAX_RANGE_REQUESTS, 8);
            let err = tokio::task::spawn_blocking(move || byte_capped.read_range(0, 16))
                .await
                .unwrap()
                .err()
                .expect("byte budget should fail");
            assert!(
                err.to_string().contains("exceeded cap"),
                "unexpected err: {err}"
            );

            server.abort();

            // 412 Precondition Failed when ETag changes between HEAD and GET.
            let (base_412, server_412) =
                spawn_mock_s3(pvol.clone(), "\"etag-v1\"", Some(412)).await;
            let url_412 = Url::parse(&format!("{base_412}/vol.h5")).unwrap();
            let storage_412 = HttpRangeStorage::new(
                build_client(&base_412),
                url_412,
                pvol.len() as u64,
                "\"etag-v1\"".into(),
                Handle::current(),
            )
            .unwrap();
            let err = tokio::task::spawn_blocking(move || storage_412.read_range(0, 16))
                .await
                .unwrap()
                .err()
                .expect("412 should fail");
            assert!(err.to_string().contains("412"), "unexpected err: {err}");
            server_412.abort();
        });
    }

    #[test]
    fn poll_site_delivers_live_sweep_and_backfill_from_mock_s3() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // Serve two distinct volumes (different scan timestamps) for live + backfill.
            let newer = synthetic_odim_pvol_u16();
            let older = synthetic_odim_pvol_u8();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let newer_arc = Arc::new(newer);
            let older_arc = Arc::new(older);
            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let newer = Arc::clone(&newer_arc);
                    let older = Arc::clone(&older_arc);
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 4096];
                        let n = match sock.read(&mut buf).await {
                            Ok(n) if n > 0 => n,
                            _ => return,
                        };
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let mut lines = req.lines();
                        let first = lines.next().unwrap_or("");
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("");
                        let mut range_hdr: Option<String> = None;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("range")
                            {
                                range_hdr = Some(v.trim().to_owned());
                            }
                        }
                        if path.starts_with("/?list-type=2") {
                            let now = Utc::now();
                            let t_new = now - chrono::Duration::minutes(5);
                            let t_old = now - chrono::Duration::minutes(10);
                            let key_old = format!(
                                "{}/fianj/{}_fianj_PVOL.h5",
                                t_old.format("%Y/%m/%d"),
                                t_old.format("%Y%m%d%H%M")
                            );
                            let key_new = format!(
                                "{}/fianj/{}_fianj_PVOL.h5",
                                t_new.format("%Y/%m/%d"),
                                t_new.format("%Y%m%d%H%M")
                            );
                            let body = format!(
                                r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult>
  <IsTruncated>false</IsTruncated>
  <Contents><Key>{key_old}</Key><ETag>"etag-old"</ETag><Size>{}</Size></Contents>
  <Contents><Key>{key_new}</Key><ETag>"etag-new"</ETag><Size>{}</Size></Contents>
</ListBucketResult>"#,
                                older.len(),
                                newer.len()
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            return;
                        }
                        let t_new_stamp = (Utc::now() - chrono::Duration::minutes(5))
                            .format("%Y%m%d%H%M")
                            .to_string();
                        let (bytes, etag) = if path.contains(&t_new_stamp) {
                            (&newer, "\"etag-new\"")
                        } else {
                            (&older, "\"etag-old\"")
                        };
                        if method == "HEAD" {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: {etag}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            return;
                        }
                        if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_owned)) {
                            let (s, e) = r.split_once('-').unwrap();
                            let start: usize = s.parse().unwrap();
                            let end: usize = e.parse::<usize>().unwrap().min(bytes.len() - 1);
                            let slice = &bytes[start..=end];
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                                bytes.len(),
                                slice.len()
                            );
                            let _ = sock.write_all(header.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                        }
                    });
                }
            });

            let (tx, mut rx) = mpsc::channel(16);
            let poller = tokio::spawn(poll_site(
                format!("http://{addr}"),
                "FIANJ".into(),
                tx,
                Vec::new(),
                false,
            ));

            let mut saw_sweep = false;
            let mut saw_backfill = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !(saw_sweep && saw_backfill) {
                let ev = tokio::time::timeout_at(deadline, rx.recv())
                    .await
                    .expect("expected live + backfill events within timeout")
                    .expect("channel open");
                match ev {
                    live::Event::Sweep {
                        site,
                        sweep,
                        complete,
                        ..
                    } => {
                        assert_eq!(site, "FIANJ");
                        assert!(complete);
                        assert_eq!(sweep.rays.len(), 4);
                        assert_eq!(sweep.gates, 6);
                        saw_sweep = true;
                    }
                    live::Event::Backfill { site, sweep, .. } => {
                        assert_eq!(site, "FIANJ");
                        assert_eq!(sweep.rays.len(), 2);
                        assert_eq!(sweep.gates, 3);
                        saw_backfill = true;
                    }
                    live::Event::Offline { site, reason } => {
                        panic!("unexpected Offline for {site}: {reason}");
                    }
                    live::Event::Silent { site, reason } => {
                        panic!("unexpected Silent for {site}: {reason}");
                    }
                }
            }

            poller.abort();
            server.abort();
        });
    }
}
