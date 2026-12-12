//! Poll-based activity ingestion from intervals.icu API.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::{Date, OffsetDateTime};

use crate::activity::{self, RawActivity, Upserted};
use crate::date::YYYY_MM_DD;
use crate::db::{self, Database};
use crate::external::{
    FetchSummary, base_url, check_status, http_client, read_body, unwrap_response,
};

const BASE_URL: &str = "https://intervals.icu/api/v1";

/// Overrides [`BASE_URL`], for tests.
const BASE_URL_ENV: &str = "HOTPOT_INTERVALS_ICU_URL";

/// HTTP Basic auth username
const AUTH_USER_KEY: &str = "API_KEY";

#[derive(Clone)]
pub struct IntervalsIcuAuth {
    api_key: String,
    base_url: String,
}

impl IntervalsIcuAuth {
    pub fn from_env() -> Option<Self> {
        let api_key = std::env::var("INTERVALS_ICU_API_KEY")
            .ok()
            .filter(|it| !it.is_empty())?;

        Some(Self {
            api_key,
            base_url: base_url(BASE_URL_ENV, BASE_URL),
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct ActivityRef {
    pub id: String,
    pub source: Option<String>,
    pub strava_id: Option<String>,
    pub external_id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct IntervalsIcuActivity {
    #[serde(skip_serializing)]
    name: Option<String>,

    #[serde(with = "time::serde::iso8601", skip_serializing)]
    start_date: OffsetDateTime,

    #[serde(rename(deserialize = "type", serialize = "activity_type"))]
    kind: Option<String>,

    #[serde(skip_serializing)]
    trainer: Option<bool>,

    #[serde(skip_serializing)]
    gear: Option<ActivityGear>,

    // Skip fields we compute consistently internally.
    #[serde(skip_serializing)]
    distance: Option<Value>,
    #[serde(skip_serializing)]
    average_speed: Option<Value>,
    #[serde(skip_serializing)]
    max_speed: Option<Value>,
    #[serde(skip_serializing)]
    elapsed_time: Option<Value>,
    #[serde(skip_serializing)]
    moving_time: Option<Value>,
    #[serde(skip_serializing)]
    total_elevation_gain: Option<Value>,
    #[serde(skip_serializing)]
    total_elevation_loss: Option<Value>,
    #[serde(skip_serializing)]
    min_altitude: Option<Value>,
    #[serde(skip_serializing)]
    max_altitude: Option<Value>,

    // Noisy base64-encoded data, not useful
    #[serde(skip_serializing)]
    skyline_chart_bytes: Option<Value>,

    // Catch-all for everything else.
    #[serde(flatten)]
    properties: Map<String, Value>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ActivityGear {
    id: String,
    name: Option<String>,
}

impl IntervalsIcuActivity {
    fn is_virtual(&self) -> bool {
        self.trainer == Some(true)
            || self
                .kind
                .as_deref()
                .is_some_and(|t| t.starts_with("Virtual"))
    }

    fn properties(&self) -> HashMap<String, Value> {
        let mut map = match serde_json::to_value(self) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        };

        if let Some(ref gear) = self.gear {
            if let Some(ref name) = gear.name {
                map.insert("activity_gear".to_string(), Value::String(name.clone()));
            }
            map.insert("gear_id".to_string(), Value::String(gear.id.clone()));
        }

        // Drop nested and null properties which won't be useful for filtering.
        map.into_iter()
            .filter(|(_, v)| !(v.is_null() || v.is_array() || v.is_object()))
            .collect()
    }
}

pub struct IntervalsIcuClient {
    http: reqwest::Client,
    api_key: String,
    base_url: String,
}

impl IntervalsIcuClient {
    pub fn new(auth: &IntervalsIcuAuth) -> Self {
        Self {
            http: http_client(),
            api_key: auth.api_key.clone(),
            base_url: auth.base_url.clone(),
        }
    }

    /// List activities newer than `oldest`
    pub async fn list_activity_ids(&self, oldest: Date) -> Result<Vec<ActivityRef>> {
        let oldest = oldest.format(YYYY_MM_DD)?;

        let res = self
            .http
            .get(format!("{}/athlete/0/activities", self.base_url))
            .basic_auth(AUTH_USER_KEY, Some(&self.api_key))
            .query(&[
                ("oldest", oldest.as_str()),
                ("fields", "id,strava_id,source,external_id"),
            ])
            .send()
            .await?;

        unwrap_response(res).await
    }

    /// Fetch full metadata for a single activity.
    pub async fn get_activity_metadata(&self, id: &str) -> Result<IntervalsIcuActivity> {
        let res = self
            .http
            .get(format!("{}/activity/{id}", self.base_url))
            .basic_auth(AUTH_USER_KEY, Some(&self.api_key))
            .send()
            .await?;

        unwrap_response(res).await
    }

    /// Download the original GPX/FIT/TCX file, returning the filename and content
    pub async fn download_file(&self, id: &str) -> Result<(String, Vec<u8>)> {
        let res = self
            .http
            .get(format!("{}/activity/{id}/file", self.base_url))
            .basic_auth(AUTH_USER_KEY, Some(&self.api_key))
            .send()
            .await?;

        let res = check_status(res).await?;

        let filename = res
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(content_disposition_filename)
            .ok_or_else(|| anyhow!("no filename in Content-Disposition for activity {id}"))?;

        let bytes = read_body(res, activity::MAX_ACTIVITY_BYTES as usize).await?;
        Ok((filename, bytes))
    }
}

/// `attachment; filename="12345.fit"` -> `12345.fit`.
fn content_disposition_filename(value: &str) -> Option<String> {
    value
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix("filename="))
        .map(|f| f.trim_matches('"').to_string())
        .filter(|f| !f.is_empty())
}

impl IntervalsIcuClient {
    /// Poll intervals.icu and ingest any new activities.
    ///
    /// An activity which can't be had doesn't stop the others. It's counted
    /// in the summary instead.
    pub async fn fetch(
        &self,
        db: &Database,
        db_config: &db::Config,
        lookback_days: u32,
    ) -> Result<FetchSummary> {
        let refs = self
            .list_activity_ids(db_config.fetch_window_start(lookback_days))
            .await?;
        let known = {
            let conn = db.connection()?;
            activity::known_files(&conn)?
        };

        let mut summary = FetchSummary::default();
        for id in filter_new_activities(refs, &known) {
            match ingest_activity(db, db_config, self, &id).await {
                Ok(true) => {
                    tracing::info!("imported intervals.icu activity {}", id);
                    summary.added += 1;
                }
                Ok(false) => {
                    // skipped (e.g. virtual, or a duplicate)
                }
                Err(e) => {
                    tracing::error!("failed to ingest intervals.icu activity {}: {}", id, e);
                    summary.failed += 1;
                }
            }
        }

        Ok(summary)
    }
}

fn filter_new_activities(refs: Vec<ActivityRef>, known: &HashSet<String>) -> Vec<String> {
    refs.into_iter()
        .filter(|r| {
            // Strava activities are not available via Intervals API
            r.source.as_deref() != Some("STRAVA")
                // Already imported this file
                && !known.contains(&format!("intervals_icu:{}", r.id))
                // Already imported (via Strava)
                && !r.strava_id.as_deref().is_some_and(|id| {
                    known.contains(&format!("strava:{}", id))
                })
                // Already imported (via Garmin)
                && !(r.source.as_deref() == Some("GARMIN_CONNECT")
                    && r.external_id.as_deref().is_some_and(|id| {
                        known.contains(&format!("garmin:{}", id))
                    }))
        })
        .map(|r| r.id)
        .collect()
}

async fn ingest_activity(
    db: &Database,
    db_config: &db::Config,
    client: &IntervalsIcuClient,
    activity_id: &str,
) -> Result<bool> {
    let meta = client.get_activity_metadata(activity_id).await?;

    if meta.is_virtual() {
        tracing::info!("skipping indoor intervals.icu activity {activity_id}");
        return Ok(false);
    }

    let title = meta.name.clone();
    let start_time = Some(meta.start_date);

    let (filename, bytes) = client.download_file(activity_id).await?;
    let (media_type, comp) = activity::get_file_type(&filename)
        .ok_or_else(|| anyhow!("unrecognized file type: {filename}"))?;
    let Some(parsed) = activity::read(Cursor::new(bytes), media_type, comp)? else {
        // No track, or a virtual activity. That's not a failure.
        tracing::info!(
            "skipping intervals.icu activity {activity_id}, nothing to import in {filename}"
        );
        return Ok(false);
    };

    let mut properties = parsed.properties;
    properties.extend(meta.properties());

    let raw = RawActivity {
        title,
        start_time,
        tracks: parsed.tracks,
        properties,
        point_times: parsed.point_times,
    };

    let mut conn = db.connection()?;
    let upserted = activity::upsert_unique(
        &mut conn,
        &format!("intervals_icu:{activity_id}"),
        raw,
        db_config,
    )?;

    if let Upserted::Duplicate { of, .. } = upserted {
        tracing::info!("skipping intervals.icu activity {activity_id}, duplicate of {of}");
        return Ok(false);
    }

    Ok(true)
}

/// Entry points for the fuzz targets in `fuzz/`. Only built by `cargo fuzz`.
#[cfg(fuzzing)]
pub mod fuzzing {
    use super::*;

    /// What a fetch does with the activity list, one activity's metadata, and
    /// its downloaded file, without the network.
    pub fn ingest(
        db: &Database,
        db_config: &db::Config,
        list_json: &[u8],
        meta_json: &[u8],
        file: &[u8],
    ) -> Result<()> {
        let known = {
            let conn = db.connection()?;
            activity::known_files(&conn)?
        };
        if let Ok(refs) = serde_json::from_slice::<Vec<ActivityRef>>(list_json) {
            let _ = filter_new_activities(refs, &known);
        }
        let _ = content_disposition_filename(&String::from_utf8_lossy(list_json));

        let meta: IntervalsIcuActivity = serde_json::from_slice(meta_json)?;
        if meta.is_virtual() {
            return Ok(());
        }
        let Some(parsed) = activity::read(
            Cursor::new(file.to_vec()),
            activity::MediaType::Fit,
            activity::Compression::None,
        )?
        else {
            return Ok(());
        };

        let mut properties = parsed.properties;
        properties.extend(meta.properties());
        let raw = RawActivity {
            title: meta.name.clone(),
            start_time: Some(meta.start_date),
            tracks: parsed.tracks,
            properties,
            point_times: parsed.point_times,
        };
        let mut conn = db.connection()?;
        activity::upsert_unique(&mut conn, "intervals_icu:fuzz", raw, db_config)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use time::macros::datetime;

    fn activity_ref(id: &str, source: Option<&str>, strava_id: Option<&str>) -> ActivityRef {
        ActivityRef {
            id: id.to_string(),
            source: source.map(str::to_string),
            strava_id: strava_id.map(str::to_string),
            external_id: None,
        }
    }

    #[test]
    fn content_disposition_parsing() {
        assert_eq!(
            content_disposition_filename("attachment; filename=\"12345.fit\""),
            Some("12345.fit".to_string())
        );
        assert_eq!(
            content_disposition_filename("inline; filename=ride.gpx"),
            Some("ride.gpx".to_string())
        );
        assert_eq!(content_disposition_filename("attachment"), None);
    }

    #[test]
    fn metadata_maps_to_canonical_keys() {
        let meta: IntervalsIcuActivity = serde_json::from_str(
            r#"{
                "id": "i167402559",
                "name": "Coffee badge",
                "type": "Ride",
                "start_date": "2026-07-20T10:59:09Z",
                "distance": 3055.5,
                "average_speed": 6.054,
                "max_speed": 8.276,
                "total_elevation_gain": 12.0,
                "gear": { "id": "b12310355", "name": "Road bike" },
                "icu_ftp": 275,
                "icu_hr_zones": [138, 153, 160]
            }"#,
        )
        .unwrap();

        assert_eq!(meta.name.as_deref(), Some("Coffee badge"));
        assert_eq!(meta.start_date, datetime!(2026-07-20 10:59:09 UTC));

        let props = meta.properties();

        assert_eq!(props["activity_type"], json!("Ride"));
        assert_eq!(props["activity_gear"], json!("Road bike"));
        assert_eq!(props["gear_id"], json!("b12310355"));
        assert_eq!(props["icu_ftp"], json!(275)); // passthrough

        // Stored under the canonical name, with the original kept.
        let mut props = props;
        crate::activity_type::apply(&mut props);
        assert_eq!(props["activity_type"], json!("cycling"));
        assert_eq!(props["source_activity_type"], json!("Ride"));
    }

    #[test]
    fn selects_only_new_non_strava_activities() {
        let known: HashSet<String> = [
            "intervals_icu:id_existing",
            "strava:19387121985",
            "garmin:24824121573",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let refs = vec![
            activity_ref("id_from_strava", Some("STRAVA"), None),
            activity_ref("id_existing", None, None),
            activity_ref(
                "id_strava_dupe",
                Some("GARMIN_CONNECT"),
                Some("19387121985"),
            ),
            activity_ref("id_new_with_strava_id", Some("GARMIN_CONNECT"), Some("222")),
            activity_ref("id_new", None, None),
            ActivityRef {
                external_id: Some("24824121573".to_string()),
                ..activity_ref("id_garmin_dupe", Some("GARMIN_CONNECT"), None)
            },
        ];

        assert_eq!(
            filter_new_activities(refs, &known),
            vec!["id_new_with_strava_id".to_string(), "id_new".to_string()]
        );
    }
}
