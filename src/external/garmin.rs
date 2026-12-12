//! Poll-based activity ingestion from the Garmin Connect Personal API.
//!
//! API docs: <https://developer.garmin.com/gc-developer-program/personal/swagger-docs/>

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};

use anyhow::{Result, anyhow};
use serde::Deserialize;
use serde_json::{Map, Value};
use time::{Date, OffsetDateTime};
use zip::ZipArchive;

use crate::activity::{self, RawActivity, Upserted};
use crate::date::YYYY_MM_DD;
use crate::db::{self, Database};
use crate::external::{
    FetchSummary, base_url, check_status, http_client, read_body, unwrap_response,
};

const BASE_URL: &str = "https://personal.connectapi.garmin.com";

/// Overrides [`BASE_URL`], for tests.
const BASE_URL_ENV: &str = "HOTPOT_GARMIN_URL";

const PAGE_SIZE: usize = 100;

/// The most pages of the activity list that are read: 100,000 activities,
/// which is 27 a day over the longest window a fetch can ask for.
const MAX_PAGES: usize = 1000;

/// The most that's read of an access token. A real one is a JWT of about a
/// kilobyte.
const MAX_TOKEN_BYTES: usize = 64 * 1024;

/// Summary fields we compute consistently internally.
const SKIPPED_PROPERTIES: &[&str] = &[
    "distance",
    "duration",
    "elapsedDuration",
    "movingDuration",
    "averageSpeed",
    "maxSpeed",
    "elevationGain",
    "elevationLoss",
    "minElevation",
    "maxElevation",
];

#[derive(Clone)]
pub struct GarminAuth {
    api_key: String,
    base_url: String,
}

impl GarminAuth {
    pub fn from_env() -> Option<Self> {
        let api_key = std::env::var("GARMIN_API_KEY")
            .ok()
            .filter(|it| !it.is_empty())?;

        Some(Self {
            api_key,
            base_url: base_url(BASE_URL_ENV, BASE_URL),
        })
    }
}

/// An entry from the activity list. The list response already carries the
/// full summary, so no per-activity metadata request is needed.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GarminActivity {
    activity_id: u64,
    activity_name: Option<String>,
    begin_timestamp: Option<i64>,
    activity_type: Option<TypeKey>,
    event_type: Option<TypeKey>,
    start_latitude: Option<f64>,

    #[serde(flatten)]
    properties: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TypeKey {
    type_key: String,
}

impl GarminActivity {
    fn type_key(&self) -> Option<&str> {
        self.activity_type.as_ref().map(|t| t.type_key.as_str())
    }

    /// Activities without a start position (manual entries, indoor
    /// workouts) have no GPS track worth downloading.
    fn has_track(&self) -> bool {
        self.start_latitude.is_some()
            && !self
                .type_key()
                .is_some_and(|t| t.contains("virtual") || t.contains("indoor"))
    }

    fn start_time(&self) -> Option<OffsetDateTime> {
        OffsetDateTime::from_unix_timestamp(self.begin_timestamp? / 1000).ok()
    }

    fn properties(&self) -> HashMap<String, Value> {
        let mut map: HashMap<String, Value> = self
            .properties
            .iter()
            .filter(|(k, v)| {
                !(SKIPPED_PROPERTIES.contains(&k.as_str())
                    // ownerId, ownerDisplayName, ownerFullName, etc. etc.
                    || k.starts_with("owner")
                    || v.is_null()
                    || v.is_array()
                    || v.is_object())
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        if let Some(ty) = self.type_key() {
            map.insert("activity_type".to_string(), Value::String(ty.to_string()));
        }

        if let Some(ref ev) = self.event_type {
            map.insert("event_type".to_string(), Value::String(ev.type_key.clone()));
        }

        map
    }
}

pub struct GarminClient {
    http: reqwest::Client,
    access_token: String,
    base_url: String,
}

impl GarminClient {
    pub async fn connect(auth: &GarminAuth) -> Result<Self> {
        let http = http_client();
        let res = http
            .post(format!(
                "{}/personalapitoken-service/personal-api/personal-api-key/token",
                auth.base_url
            ))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("ApiKey {}", auth.api_key),
            )
            .send()
            .await?;

        let res = check_status(res).await.map_err(|e| {
            anyhow!("failed to obtain Garmin access token (did your key expire?): {e}")
        })?;

        // The response body is the bare JWT, not a JSON object.
        let access_token = read_body(res, MAX_TOKEN_BYTES).await?;
        let access_token = String::from_utf8_lossy(&access_token).trim().to_string();

        Ok(Self {
            http,
            access_token,
            base_url: auth.base_url.clone(),
        })
    }

    /// Exchange the API key for a token, then fetch.
    pub async fn fetch_with(
        auth: &GarminAuth,
        db: &Database,
        db_config: &db::Config,
        lookback_days: u32,
    ) -> Result<FetchSummary> {
        Self::connect(auth)
            .await?
            .fetch(db, db_config, lookback_days)
            .await
    }

    pub async fn list_activities(&self, oldest: Date) -> Result<Vec<GarminActivity>> {
        Ok(self.list(oldest).await?.0)
    }

    /// The activities since `oldest`, and how many more entries of the list
    /// couldn't be read.
    async fn list(&self, oldest: Date) -> Result<(Vec<GarminActivity>, usize)> {
        let oldest = oldest.format(YYYY_MM_DD)?;
        let mut all = Vec::new();
        let mut unreadable = 0;
        // An activity can turn up on two pages, if the list changes while
        // it's being read.
        let mut seen = HashSet::new();
        let mut start = 0;

        for _ in 0..MAX_PAGES {
            let res = self
                .http
                .get(format!(
                    "{}/activitylist-service/activities/search/activities",
                    self.base_url
                ))
                .bearer_auth(&self.access_token)
                .query(&[
                    ("startDate", oldest.as_str()),
                    ("start", &start.to_string()),
                    ("limit", &PAGE_SIZE.to_string()),
                ])
                .send()
                .await?;

            // One entry which can't be read shouldn't cost all the others.
            let page: Vec<Value> = unwrap_response(res).await?;
            let page_len = page.len();
            let known = all.len();
            for entry in page {
                match serde_json::from_value::<GarminActivity>(entry) {
                    Ok(activity) if seen.insert(activity.activity_id) => all.push(activity),
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!("unreadable entry in Garmin's activity list: {e}");
                        unreadable += 1;
                    }
                }
            }
            start += page_len;

            // A full page of nothing new is a list which repeats itself, and
            // would never end.
            if page_len < PAGE_SIZE || all.len() == known {
                return Ok((all, unreadable));
            }
        }

        Err(anyhow!(
            "Garmin's activity list didn't end within {MAX_PAGES} pages"
        ))
    }

    /// Download the original GPX/FIT/TCX file, returning the filename and content.
    pub async fn download_file(&self, id: u64) -> Result<(String, Vec<u8>)> {
        let res = self
            .http
            .get(format!(
                "{}/download-service/files/activity/{id}",
                self.base_url
            ))
            .bearer_auth(&self.access_token)
            .send()
            .await?;

        let res = check_status(res).await?;
        let bytes = read_body(res, activity::MAX_ACTIVITY_BYTES as usize).await?;
        extract_activity_file(&bytes)
    }

    /// Poll Garmin and ingest any new activities.
    ///
    /// An activity which can't be had doesn't stop the others. It's counted
    /// in the summary instead.
    pub async fn fetch(
        &self,
        db: &Database,
        db_config: &db::Config,
        lookback_days: u32,
    ) -> Result<FetchSummary> {
        let (activities, unreadable) = self
            .list(db_config.fetch_window_start(lookback_days))
            .await?;
        let known = {
            let conn = db.connection()?;
            activity::known_files(&conn)?
        };

        let mut summary = FetchSummary {
            added: 0,
            failed: unreadable,
        };
        for meta in filter_new_activities(activities, &known) {
            let id = meta.activity_id;
            match self.ingest(db, db_config, meta).await {
                Ok(true) => {
                    tracing::info!("imported Garmin activity {}", id);
                    summary.added += 1;
                }
                Ok(false) => {
                    // skipped (a duplicate, or nothing to import)
                }
                Err(e) => {
                    tracing::error!("failed to ingest Garmin activity {}: {}", id, e);
                    summary.failed += 1;
                }
            }
        }

        Ok(summary)
    }

    async fn ingest(
        &self,
        db: &Database,
        db_config: &db::Config,
        meta: GarminActivity,
    ) -> Result<bool> {
        let (filename, bytes) = self.download_file(meta.activity_id).await?;
        let (media_type, comp) = activity::get_file_type(&filename)
            .ok_or_else(|| anyhow!("unrecognized file type: {filename}"))?;
        let Some(parsed) = activity::read(Cursor::new(bytes), media_type, comp)? else {
            // No track, or a virtual activity. That's not a failure.
            tracing::info!(
                "skipping Garmin activity {}, nothing to import in {filename}",
                meta.activity_id
            );
            return Ok(false);
        };

        let mut properties = parsed.properties;
        properties.extend(meta.properties());

        let raw = RawActivity {
            start_time: meta.start_time().or(parsed.start_time),
            title: meta.activity_name.or(parsed.title),
            tracks: parsed.tracks,
            properties,
            point_times: parsed.point_times,
        };

        let mut conn = db.connection()?;
        let upserted = activity::upsert_unique(
            &mut conn,
            &format!("garmin:{}", meta.activity_id),
            raw,
            db_config,
        )?;

        if let Upserted::Duplicate { of, .. } = upserted {
            tracing::info!(
                "skipping Garmin activity {}, duplicate of {of}",
                meta.activity_id
            );
            return Ok(false);
        }

        Ok(true)
    }
}

/// Garmin always serves downloads as a zip, even for a single file.
fn extract_activity_file(zip_bytes: &[u8]) -> Result<(String, Vec<u8>)> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))?;

    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        let name = entry.name()?.into_owned();

        // Check if this is a file we can parse, return the first one we can
        if activity::get_file_type(&name).is_some() {
            // The size in the archive's directory is whatever the archive
            // says it is, so count what comes out instead.
            let mut buf = vec![];
            entry
                .take(activity::MAX_ACTIVITY_BYTES + 1)
                .read_to_end(&mut buf)?;
            if buf.len() as u64 > activity::MAX_ACTIVITY_BYTES {
                return Err(anyhow!(
                    "{name} is larger than {} bytes",
                    activity::MAX_ACTIVITY_BYTES
                ));
            }

            return Ok((name, buf));
        }
    }

    Err(anyhow!("no activity file in archive"))
}

fn filter_new_activities(
    activities: Vec<GarminActivity>,
    known: &HashSet<String>,
) -> Vec<GarminActivity> {
    activities
        .into_iter()
        .filter(|a| a.has_track() && !known.contains(&format!("garmin:{}", a.activity_id)))
        .collect()
}

/// Entry points for the fuzz targets in `fuzz/`. Only built by `cargo fuzz`.
#[cfg(fuzzing)]
pub mod fuzzing {
    use super::*;

    /// What a fetch does with the activity list and one downloaded archive,
    /// without the network.
    pub fn ingest(
        db: &Database,
        db_config: &db::Config,
        list_json: &[u8],
        zip_bytes: &[u8],
    ) -> Result<()> {
        let activities: Vec<GarminActivity> = serde_json::from_slice(list_json)?;
        let known = {
            let conn = db.connection()?;
            activity::known_files(&conn)?
        };
        let file = extract_activity_file(zip_bytes);

        for meta in filter_new_activities(activities, &known) {
            let Ok((filename, bytes)) = &file else {
                let _ = (meta.start_time(), meta.properties());
                continue;
            };
            let Some((media_type, comp)) = activity::get_file_type(filename) else {
                continue;
            };
            let Ok(Some(parsed)) = activity::read(Cursor::new(bytes.clone()), media_type, comp)
            else {
                continue;
            };

            let mut properties = parsed.properties;
            properties.extend(meta.properties());
            let raw = RawActivity {
                start_time: meta.start_time().or(parsed.start_time),
                title: meta.activity_name.or(parsed.title),
                tracks: parsed.tracks,
                properties,
                point_times: parsed.point_times,
            };
            let mut conn = db.connection()?;
            activity::upsert_unique(
                &mut conn,
                &format!("garmin:{}", meta.activity_id),
                raw,
                db_config,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use time::macros::datetime;

    const ACTIVITIES_JSON: &str = include_str!("../../tests/fixtures/garmin/activities.json");
    const ACTIVITY_ZIP: &[u8] = include_bytes!("../../tests/fixtures/garmin/activity.zip");

    fn fixture_activities() -> Vec<GarminActivity> {
        serde_json::from_str(ACTIVITIES_JSON).unwrap()
    }

    #[test]
    fn metadata_maps_to_canonical_keys() {
        let meta = fixture_activities().remove(0);

        assert_eq!(meta.activity_name.as_deref(), Some("Morning Ride"));
        assert_eq!(meta.start_time(), Some(datetime!(2026-01-01 09:00:00 UTC)));

        let props = meta.properties();

        assert_eq!(props["activity_type"], json!("cycling"));
        assert_eq!(props["event_type"], json!("uncategorized"));
        assert_eq!(props["manufacturer"], json!("GARMIN"));
        assert!(props.contains_key("calories"));
        assert!(!props.contains_key("distance"));
        assert!(!props.contains_key("averageSpeed"));
        assert!(!props.contains_key("activityId"));
        assert!(!props.contains_key("ownerDisplayName"));
        assert!(!props.contains_key("privacy"));
        assert!(!props.contains_key("splitSummaries"));
    }

    #[test]
    fn type_keys_are_stored_under_canonical_names() {
        let stored = |type_key: &str| {
            let mut meta = fixture_activities().remove(0);
            meta.activity_type = Some(TypeKey {
                type_key: type_key.to_string(),
            });

            let mut props = meta.properties();
            crate::activity_type::apply(&mut props);
            (
                props["activity_type"].clone(),
                props.get("source_activity_type").cloned(),
            )
        };

        // Most of Garmin's keys are the canonical names already.
        assert_eq!(stored("cycling"), (json!("cycling"), None));
        assert_eq!(stored("mountain_biking"), (json!("mountain_biking"), None));
        assert_eq!(
            stored("road_biking"),
            (json!("road_cycling"), Some(json!("road_biking")))
        );
    }

    #[test]
    fn selects_only_new_outdoor_activities() {
        let activities = fixture_activities();
        let ids = |known: &HashSet<String>| -> Vec<u64> {
            filter_new_activities(fixture_activities(), known)
                .into_iter()
                .map(|a| a.activity_id)
                .collect()
        };

        assert_eq!(activities.len(), 3);
        assert_eq!(ids(&HashSet::new()), vec![1000000001]);
        assert!(ids(&["garmin:1000000001".to_string()].into()).is_empty());
    }

    #[test]
    fn extracts_and_parses_downloaded_zip() {
        let (name, bytes) = extract_activity_file(ACTIVITY_ZIP).unwrap();
        assert_eq!(name, "1000000001_ACTIVITY.fit");

        let (media_type, comp) = activity::get_file_type(&name).unwrap();
        let parsed = activity::read(Cursor::new(bytes), media_type, comp)
            .unwrap()
            .unwrap();
        assert!(!parsed.tracks.0.is_empty());
    }
}
