use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Cursor;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::{Body, HttpBody};
use axum::extract::Request;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum_extra::TypedHeader;
use axum_extra::headers::Authorization;
use axum_extra::headers::authorization::Bearer;
use rust_embed::Embed;
use serde::{Deserialize, Deserializer};
use time::Date;
use tokio::runtime::Runtime;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::{DefaultOnFailure, TraceLayer};
use tracing::Level;

use crate::db::{ActivityFilter, Config as DbConfig, Database, MAX_FETCH_LOOKBACK_DAYS};
use crate::external::FetchSummary;
use crate::external::garmin::{GarminAuth, GarminClient};
use crate::external::intervals_icu::{IntervalsIcuAuth, IntervalsIcuClient};
use crate::filter::PropertyFilter;
use crate::raster::LinearGradient;
use crate::strava;
use crate::strava::StravaAuth;
use crate::tile::{LngLat, Tile, WebMercatorViewport, mercator_pixel_scale};
use crate::{activity, inspect, raster};

#[derive(Clone)]
pub struct Config {
    pub cors: bool,
    pub upload_token: Option<String>,
    pub routes: RouteConfig,
}

#[derive(Clone)]
pub struct RouteConfig {
    pub tiles: bool,
    pub strava_webhook: bool,
    pub strava_auth: bool,
    pub upload: bool,
    pub render: bool,
    pub fetch: bool,
    pub inspect: bool,
}

#[derive(Embed)]
#[folder = "src/web/"]
struct StaticAsset;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Database>,
    pub db_config: Arc<DbConfig>,
    pub strava: Option<StravaAuth>,
    pub intervals_icu: Option<IntervalsIcuAuth>,
    pub garmin: Option<GarminAuth>,
    pub config: Config,
    /// Held by the one fetch which is running. See [`fetch_source`].
    pub fetch_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Config {
    fn build_router<S>(&self, db: Database) -> Result<Router<S>> {
        let span = tracing::span!(Level::INFO, "build_router");
        let _guard = span.enter();

        let trace = TraceLayer::new_for_http()
            .on_response(trace_request)
            .on_failure(DefaultOnFailure::new());

        let mut router = Router::new();
        if self.routes.tiles {
            tracing::info!("/ (web ui)");
            tracing::info!("/tile/{{z}}/{{x}}/{{y}} (tile rendering)");
            tracing::info!("/api/property-values (property values for the web ui)");

            router = router
                .route("/", get(index))
                .route("/static/{*path}", get(static_file))
                .route("/tile/{z}/{x}/{y}", get(render_tile))
                .route("/api/activity-count", get(get_activity_count))
                .route("/api/property-values", get(get_property_values));
        }

        let mut strava_routes = Router::new();
        let mut use_strava_auth = false;
        if self.routes.strava_webhook {
            tracing::info!("/strava/webhook (strava activity upload webhook)");

            strava_routes = strava_routes.merge(strava::webhook_routes());
            use_strava_auth = true;
        }

        if self.routes.strava_auth {
            tracing::info!("/strava/auth (strava api oauth)");

            strava_routes = strava_routes.merge(strava::auth_routes());
            use_strava_auth = true;
        }

        if use_strava_auth {
            router = router.nest("/strava", strava_routes);
        }

        if self.routes.upload {
            tracing::info!("/upload (http activity upload)");

            if self.upload_token.is_none() {
                tracing::warn!(
                    "HOTPOT_UPLOAD_TOKEN not set, unauthenticated uploads will be allowed"
                );
            }

            router = router
                .route("/upload", post(upload_activity))
                .layer(DefaultBodyLimit::max(15 * 1024 * 1024));
        }

        if self.routes.render {
            tracing::info!("/render (image export)");

            router = router.route("/render", get(render_viewport));
        }

        if self.routes.inspect {
            tracing::info!("/api/activities/inspect (activity lookup)");

            router = router.route("/api/activities/inspect", get(get_activities_inspect));
        }

        if self.routes.fetch {
            tracing::info!("/fetch/{{source}}");

            router = router.route("/fetch/{source}", post(fetch_source));
        }

        if self.cors {
            let cors = CorsLayer::new()
                .allow_methods([Method::GET])
                .allow_origin(Any);

            router = router.layer(cors);
        }

        // TODO: possibly better better as an Option
        let strava = if use_strava_auth {
            let auth = StravaAuth::from_env().map_err(|err| {
                anyhow!(
                    "Failed to load Strava credentials from environment: {}",
                    err
                )
            })?;

            Some(auth)
        } else {
            None
        };

        let db_config = db.load_config()?;

        let router = router
            .layer(axum::middleware::from_fn(store_request_data))
            .layer(trace)
            .with_state(AppState {
                config: self.clone(),
                strava,
                intervals_icu: IntervalsIcuAuth::from_env(),
                garmin: GarminAuth::from_env(),
                fetch_lock: Arc::default(),
                db: Arc::new(db),
                db_config: Arc::new(db_config),
            });

        Ok(router)
    }
}

async fn run_async(addr: SocketAddr, db: Database, config: Config) -> Result<()> {
    tracing::info!("starting server on http://{}", addr);
    let router = config.build_router(db)?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router).await?;

    Ok(())
}

pub fn run_blocking(addr: SocketAddr, db: Database, config: Config) -> Result<()> {
    let rt = Runtime::new()?;
    let fut = run_async(addr, db, config);
    rt.block_on(fut)?;
    Ok(())
}

/// Make JSON safe to put inside a `<script>` element. A `</script>` or
/// `<!--` in a string (eg: a property name from an imported CSV) would
/// otherwise end the script or change how the rest of it is read.
fn script_json(json: &str) -> String {
    json.replace('<', "\\u003c")
}

async fn index(
    State(AppState {
        config,
        db,
        db_config,
        ..
    }): State<AppState>,
) -> impl IntoResponse {
    let index_file = StaticAsset::get("index.html").expect("missing file");
    let html = std::str::from_utf8(&index_file.data).expect("valid utf8");
    let properties = db
        .count_properties()
        .and_then(|props| Ok(serde_json::to_string(&props)?))
        .unwrap_or_else(|err| {
            tracing::error!("failed to generate activity properties: {:?}", err);
            "{}".to_string()
        });

    let gradient_presets = serde_json::to_string(
        &raster::PRESETS
            .iter()
            .map(|p| {
                serde_json::json!({
                    "name": p.name,
                    "theme": p.theme,
                    "stops": p.stops_string(),
                })
            })
            .collect::<Vec<_>>(),
    )
    .expect("serializable");

    // Dynamically inject config
    let html = html.replace(
        "// $INJECT$",
        format!(
            "\
            globalThis.UPLOADS_ENABLED = {};
            globalThis.RENDER_ENABLED = {};
            globalThis.INSPECT_ENABLED = {};
            globalThis.ACTIVITY_PROPERTIES = {};
            globalThis.GRADIENT_PRESETS = {};
            globalThis.HOTPOT_VERSION = {};
            globalThis.MAX_ZOOM = {};
        ",
            config.routes.upload,
            config.routes.render,
            config.routes.inspect,
            script_json(&properties),
            script_json(&gradient_presets),
            script_json(&serde_json::Value::from(env!("VERSION_STRING")).to_string()),
            // Tiles above the highest stored zoom level are a 404.
            db_config.zoom_levels.iter().max().copied().unwrap_or(0),
        )
        .as_str(),
    );

    axum::response::Html(html)
}

async fn static_file(uri: Uri) -> impl IntoResponse {
    let path = uri.path().trim_start_matches('/');

    match StaticAsset::get(path) {
        Some(content) => {
            let mime = match path.split_once('.') {
                Some((_, "js")) => "text/javascript",
                Some((_, "css")) => "text/css",
                _ => "application/octet-stream",
            };
            ([(header::CONTENT_TYPE, mime)], content.data).into_response()
        }

        None => (StatusCode::NOT_FOUND, "404 Not Found").into_response(),
    }
}

/// Shared filter params
#[derive(Debug, Deserialize)]
struct FilterParams {
    #[serde(default, with = "crate::date::parse")]
    before: Option<Date>,
    #[serde(default, with = "crate::date::parse")]
    after: Option<Date>,
    #[serde(default)]
    filter: Option<PropertyFilter>,
}

impl From<FilterParams> for ActivityFilter {
    fn from(params: FilterParams) -> Self {
        ActivityFilter::new(params.before, params.after, params.filter)
    }
}

#[derive(Debug, Deserialize)]
struct StyleParams {
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    gradient: Option<LinearGradient>,
    /// What to answer for a tile with nothing in it. The default is a 204
    /// with no body.
    #[serde(default)]
    empty: Option<EmptyTile>,
}

/// An answer for a tile with nothing in it, for clients which don't take a
/// 204 as "nothing here". JOSM shows such a tile as still loading, and iD as
/// failed.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum EmptyTile {
    /// A 200 with a fully transparent PNG of the tile's size.
    Png,
}

impl StyleParams {
    fn gradient(&self) -> Result<&LinearGradient, &'static str> {
        match (&self.gradient, self.color.as_deref()) {
            (Some(gradient), None) => Ok(gradient),
            (Some(_), Some(_)) => Err("cannot specify both gradient and color"),
            (None, None) => Ok(&raster::ORANGE.gradient),
            (None, Some(name)) => raster::preset(name)
                .map(|p| &p.gradient)
                .ok_or("invalid color name"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RenderViewQueryParams {
    bounds: String,
    width: u32,
    height: u32,
}

#[derive(Debug, Deserialize)]
struct InspectQueryParams {
    lng: f64,
    lat: f64,
    radius: f64,
    zoom: u8,
}

/// Handle the `y` part of an `/z/x/y` or `/z/x/y@2x` URL
struct TileYParam {
    y: u32,
    tile_size: u32,
}

impl<'de> Deserialize<'de> for TileYParam {
    fn deserialize<D>(deserializer: D) -> Result<TileYParam, D::Error>
    where
        D: Deserializer<'de>,
    {
        let param = String::deserialize(deserializer)?;
        let (y_str, size) = param.split_once('@').unwrap_or((&param, "1x"));

        let y = u32::from_str(y_str).map_err(serde::de::Error::custom)?;
        let tile_size = match size {
            "small" => 256,
            "1x" => 512,
            "2x" => 1024,
            _ => {
                return Err(serde::de::Error::custom(format!(
                    "invalid tile size: {}",
                    size
                )));
            }
        };

        Ok(TileYParam { tile_size, y })
    }
}

async fn get_activity_count(
    State(AppState { db, .. }): State<AppState>,
    Query(filter): Query<FilterParams>,
    Query(_style): Query<StyleParams>,
) -> impl IntoResponse {
    match db.activity_count(&filter.into()) {
        Ok(num_activities) => (StatusCode::OK, num_activities.to_string()).into_response(),
        Err(err) => {
            tracing::error!("failed to count activities: {:?}", err);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Most distinct values `/api/property-values` returns for a property.
const MAX_PROPERTY_VALUES: usize = 100;

#[derive(Debug, Deserialize)]
struct PropertyValuesQueryParams {
    key: String,
}

async fn get_property_values(
    State(AppState { db, .. }): State<AppState>,
    Query(params): Query<PropertyValuesQueryParams>,
    Query(filter): Query<FilterParams>,
) -> impl IntoResponse {
    blocking_response(move || {
        match db
            .property_values(&params.key, &filter.into(), MAX_PROPERTY_VALUES)
            .and_then(|values| Ok(serde_json::to_vec(&values)?))
        {
            Ok(body) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                body,
            )
                .into_response(),
            Err(err) => {
                tracing::error!("failed to list property values: {:?}", err);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    })
    .await
}

async fn get_activities_inspect(
    State(AppState { db, db_config, .. }): State<AppState>,
    Query(params): Query<InspectQueryParams>,
    Query(filter): Query<FilterParams>,
) -> impl IntoResponse {
    const MAX_ZOOM: u8 = 22;
    const MAX_RADIUS_PX: f64 = 64.0;

    if !params.lng.is_finite() || !params.lat.is_finite() {
        return (StatusCode::BAD_REQUEST, "lng/lat out of bounds").into_response();
    }

    if params.zoom > MAX_ZOOM {
        return (StatusCode::BAD_REQUEST, "zoom out of bounds").into_response();
    }

    let Some(center) = LngLat::new(params.lng, params.lat).xy() else {
        return (StatusCode::BAD_REQUEST, "lng/lat out of bounds").into_response();
    };

    let radius_px = params.radius * center.meter_scale() * mercator_pixel_scale(params.zoom, 256);
    if params.radius <= 0.0 || !params.radius.is_finite() || radius_px > MAX_RADIUS_PX {
        return (StatusCode::BAD_REQUEST, "radius out of bounds").into_response();
    }

    blocking_response(move || {
        match inspect::activities_at(
            &db,
            &db_config,
            &filter.into(),
            center,
            params.radius,
            params.zoom,
        )
        .and_then(|geojson| Ok(serde_json::to_vec(&geojson)?))
        {
            Ok(body) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/geo+json")],
                body,
            )
                .into_response(),
            Err(err) => {
                tracing::error!("error looking up activities: {:?}", err);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    })
    .await
}

async fn render_viewport(
    State(AppState { db, db_config, .. }): State<AppState>,
    Query(params): Query<RenderViewQueryParams>,
    Query(filter): Query<FilterParams>,
    Query(style): Query<StyleParams>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let viewport = match WebMercatorViewport::from_str(&params.bounds) {
        Ok(viewport) => viewport,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("invalid viewport given: {:?}", err),
            )
                .into_response();
        }
    };

    if params.height == 0 || params.height > 3000 || params.width == 0 || params.width > 3000 {
        return (
            StatusCode::BAD_REQUEST,
            "width/height must be in bounds [1, 3000]",
        )
            .into_response();
    }

    let filter = ActivityFilter::from(filter);

    blocking_response(move || {
        let etag = match check_etag(&db, &headers) {
            Ok(etag) => etag,
            Err(status) => return status.into_response(),
        };

        let gradient = match style.gradient() {
            Ok(value) => value,
            Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
        };

        raster::render_view(
            viewport,
            gradient,
            params.width,
            params.height,
            &filter,
            &db,
            &db_config,
        )
        .and_then(|png| {
            Ok(cached_response(StatusCode::OK, &etag)
                .header(header::CONTENT_TYPE, "image/png")
                .body(png)?
                .into_parts()
                .into_response())
        })
        .unwrap_or_else(|err| {
            tracing::error!("error rendering tile: {:?}", err);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })
    })
    .await
}

async fn render_tile(
    State(AppState { db, db_config, .. }): State<AppState>,
    Path((z, x, y_param)): Path<(u8, u32, TileYParam)>,
    Query(filter): Query<FilterParams>,
    Query(style): Query<StyleParams>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Fail fast when tile is higher zoom level than we store data for.
    if db_config.source_level(z).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }

    let tile = Tile { x, y: y_param.y, z };
    if !tile.is_valid() {
        return (StatusCode::BAD_REQUEST, "tile out of bounds").into_response();
    }

    blocking_response(move || {
        let etag = match check_etag(&db, &headers) {
            Ok(etag) => etag,
            Err(status) => return status.into_response(),
        };

        let gradient = match style.gradient() {
            Ok(value) => value,
            Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
        };

        raster::rasterize_tile(tile, y_param.tile_size, &filter.into(), &db, &db_config)
            .and_then(|raster| match raster {
                Some(raster) => Ok(cached_response(StatusCode::OK, &etag)
                    .header(header::CONTENT_TYPE, "image/png")
                    .body(raster.encode_png(gradient))?
                    .into_parts()
                    .into_response()),
                None if style.empty == Some(EmptyTile::Png) => {
                    Ok(cached_response(StatusCode::OK, &etag)
                        .header(header::CONTENT_TYPE, "image/png")
                        .body(raster::encode_empty_png(
                            y_param.tile_size,
                            y_param.tile_size,
                            gradient,
                        ))?
                        .into_parts()
                        .into_response())
                }
                None => Ok(cached_response(StatusCode::NO_CONTENT, &etag)
                    .body(Body::empty())
                    .unwrap()
                    .into_response()),
            })
            .unwrap_or_else(|err| {
                tracing::error!("error rendering tile: {:?}", err);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            })
    })
    .await
}

/// Run blocking work (SQLite queries, rasterizing, PNG encoding) on tokio's
/// blocking thread pool, so it doesn't stall the async worker threads that
/// every other connection shares.
async fn blocking_response<F>(work: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|err| {
            tracing::error!("request handler failed: {:?}", err);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })
}

// Build a partial response with Cache-Control and Etag headers set.
//
// - `public`: Allows caching by any cache (CDNs, proxies, browsers)
// - `max-age=0`: Forces revalidation on every request to ensure freshness
// - `stale-while-revalidate=86400`: Allows using stale content for 24 hours
//
// This provides immediate responses to users while ensuring they eventually see fresh data,
// with graceful degradation if the server is unavailable.
fn cached_response(status: StatusCode, etag: &str) -> axum::http::response::Builder {
    Response::builder()
        .status(status)
        .header(header::ETAG, etag)
        .header(
            header::CACHE_CONTROL,
            "public, max-age=0, stale-while-revalidate=86400",
        )
}

// Right now we assume that if the activity count changes then new data was
// added. You could trivially come up with a counter-example for this, but why
// would you want to?
fn generate_etag(db: &Database) -> Result<String, StatusCode> {
    let activity_count = db
        .activity_count(&ActivityFilter::default())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let mut hasher = DefaultHasher::new();
    activity_count.hash(&mut hasher);

    Ok(hasher.finish().to_string())
}

// Check if the request's ETag matches the current content
fn check_etag(db: &Database, headers: &HeaderMap) -> Result<String, StatusCode> {
    let client_etag = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|s| s.to_str().ok())
        .map(|s| s.trim_matches('"'));

    let etag = generate_etag(db)?;
    if let Some(t) = client_etag
        && t == etag
    {
        return Err(StatusCode::NOT_MODIFIED);
    }

    Ok(etag)
}

fn is_authenticated(
    config: &Config,
    auth_header: Option<TypedHeader<Authorization<Bearer>>>,
) -> bool {
    match (&config.upload_token, auth_header) {
        (Some(expected), Some(actual)) => actual.0.token() == expected.as_str(),
        (Some(_), None) => false,
        (None, _) => true,
    }
}

async fn upload_activity(
    State(AppState {
        db,
        db_config,
        config,
        ..
    }): State<AppState>,
    auth_header: Option<TypedHeader<Authorization<Bearer>>>,
    mut multipart: Multipart,
) -> impl IntoResponse {
    if !is_authenticated(&config, auth_header) {
        return (StatusCode::UNAUTHORIZED, "bad token");
    }

    let mut any_added = false;
    let mut have_file = false;

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => return (err.status(), "invalid multipart request"),
        };

        if field.name() != Some("file") {
            continue;
        }
        have_file = true;

        let file_name = match field.file_name() {
            Some(f) => f.to_string(),
            None => return (StatusCode::BAD_REQUEST, "no filename"),
        };

        let Some((media_type, comp)) = activity::get_file_type(&file_name) else {
            return (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unrecognized file type");
        };

        tracing::info!(
            "uploading file: {} (type: {:?}, compression: {:?})",
            file_name,
            media_type,
            comp
        );

        let bytes = match field.bytes().await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!("failed to read uploaded file: {}", err);
                return (err.status(), "invalid multipart request");
            }
        };

        // Reading and storing a file is CPU and SQLite work, tens of
        // milliseconds for a long activity and far more for a file made to be
        // slow. On an async worker thread that would hold up every other
        // connection the thread serves.
        let (db, db_config) = (db.clone(), db_config.clone());
        let stored = tokio::task::spawn_blocking(move || {
            store_upload(&db, &db_config, &file_name, media_type, comp, bytes)
        })
        .await;

        match stored {
            Ok(Ok(added)) => any_added |= added,
            Ok(Err(response)) => return response,
            Err(err) => {
                tracing::error!("upload failed: {:?}", err);
                return (StatusCode::INTERNAL_SERVER_ERROR, "something went wrong");
            }
        }
    }

    if !have_file {
        return (StatusCode::BAD_REQUEST, "no file");
    }

    // A file which is already here under another name isn't an error: what
    // was asked for is true, the activity is on the map.
    if any_added {
        (StatusCode::OK, "activity added")
    } else {
        (StatusCode::OK, "duplicate activity, not added")
    }
}

/// Read the activities in an uploaded file and store them. Returns whether
/// any was added (rather than all being duplicates), or the response to give
/// if the file couldn't be stored.
fn store_upload(
    db: &Database,
    db_config: &DbConfig,
    file_name: &str,
    media_type: activity::MediaType,
    comp: activity::Compression,
    bytes: axum::body::Bytes,
) -> Result<bool, (StatusCode, &'static str)> {
    let reader = Cursor::new(bytes);

    // A GPX file can hold several tracks, each stored as its own activity.
    let file_key = format!("upload:{}", file_name);
    let mut added = 0;
    let mut duplicates = 0;
    let mut tracks = 0;
    let mut read_whole_file = true;
    // Keys of the tracks with nothing in them to store
    let mut empty = vec![];
    for (index, activity) in activity::read_all(reader, media_type, comp, false).enumerate() {
        tracks = index + 1;
        let activity = match activity {
            Ok(Some(activity)) => activity,
            Ok(None) => {
                empty.push(activity::track_key(&file_key, index));
                continue;
            }
            Err(err) => {
                tracing::error!(track = index + 1, "failed to read activity: {:?}", err);
                read_whole_file = false;
                continue;
            }
        };

        let activity_id = activity::track_key(&file_key, index);

        match db.connection().and_then(|mut conn| {
            activity::upsert_unique(&mut conn, &activity_id, activity, db_config)
        }) {
            Ok(activity::Upserted::Duplicate { of, .. }) => {
                tracing::info!(
                    file = activity_id,
                    duplicate_of = of,
                    "not added, duplicate of another activity"
                );
                duplicates += 1;
            }
            Ok(_) => added += 1,
            Err(err) => {
                tracing::error!("failed to insert activity: {:?}", err);
                return Err((StatusCode::INTERNAL_SERVER_ERROR, "something went wrong"));
            }
        }
    }

    if added == 0 && duplicates == 0 {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "couldn't read file"));
    }

    // The same name again replaces what was there. If the file now has
    // fewer tracks, the tracks it no longer has go too. (Not after a read
    // error: then how many tracks the file has isn't known.) So does
    // what was stored for a track which is still there but is empty now.
    if let Err(err) = db.connection().and_then(|mut conn| {
        activity::delete_keys(&mut conn, &empty)?;
        if read_whole_file {
            activity::delete_tracks_beyond(&mut conn, &file_key, tracks)?;
        }
        Ok(())
    }) {
        tracing::error!("failed to remove old tracks: {:?}", err);
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "something went wrong"));
    }

    Ok(added > 0)
}

/// Number of days a fetch looks back for new activities when `?lookback` is not
/// given.
const DEFAULT_FETCH_LOOKBACK_DAYS: u32 = 30;

#[derive(Debug, Deserialize)]
struct FetchQueryParams {
    lookback: Option<u32>,
}

/// Fetch a single named source, ingesting any new activities. Returns `None` if
/// the source is unknown or has no credentials configured.
async fn run_fetch(state: &AppState, source: &str, lookback: u32) -> Option<Result<FetchSummary>> {
    match source {
        "intervals.icu" => {
            let auth = state.intervals_icu.as_ref()?;
            let client = IntervalsIcuClient::new(auth);
            Some(client.fetch(&state.db, &state.db_config, lookback).await)
        }
        "garmin" => {
            let auth = state.garmin.as_ref()?;
            Some(GarminClient::fetch_with(auth, &state.db, &state.db_config, lookback).await)
        }
        _ => None,
    }
}

async fn fetch_source(
    State(state): State<AppState>,
    Path(source): Path<String>,
    Query(params): Query<FetchQueryParams>,
    auth_header: Option<TypedHeader<Authorization<Bearer>>>,
) -> impl IntoResponse {
    if !is_authenticated(&state.config, auth_header) {
        return (StatusCode::UNAUTHORIZED, "bad token".to_string());
    }

    let lookback_days = params.lookback.unwrap_or(DEFAULT_FETCH_LOOKBACK_DAYS);
    if lookback_days > MAX_FETCH_LOOKBACK_DAYS {
        return (
            StatusCode::BAD_REQUEST,
            format!("lookback must be at most {MAX_FETCH_LOOKBACK_DAYS} days"),
        );
    }

    // One fetch at a time. A fetch decides what's new before it downloads
    // anything, so two which run together both download everything, and both
    // count it as theirs. The second to arrive waits here, and then finds
    // what the first one stored.
    let _running = state.fetch_lock.lock().await;

    match run_fetch(&state, &source, lookback_days).await {
        Some(Ok(FetchSummary { added, failed: 0 })) => {
            (StatusCode::OK, format!("ingested {added} activities"))
        }
        Some(Ok(FetchSummary { added, failed })) => {
            tracing::error!("{source} fetch failed for {failed} activities");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("ingested {added} activities, {failed} failed"),
            )
        }
        Some(Err(e)) => {
            tracing::error!("{source} fetch failed: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "fetch failed".to_string(),
            )
        }
        None => (
            StatusCode::NOT_FOUND,
            format!("unknown or unconfigured source: {source}"),
        ),
    }
}

#[derive(Clone)]
struct RequestData {
    method: Method,
    uri: Uri,
}

async fn store_request_data(req: Request, next: Next) -> Response {
    let data = RequestData {
        method: req.method().clone(),
        uri: req.uri().clone(),
    };

    let mut res = next.run(req).await;
    res.extensions_mut().insert(data);

    res
}

/// A request's URI as it goes in the log. Strava's requests carry secrets in
/// their query: the webhook's verify token, and the OAuth authorization code.
/// So the query of anything under `/strava` is left out.
fn loggable_uri(uri: &Uri) -> String {
    let is_strava = uri.path() == "/strava" || uri.path().starts_with("/strava/");
    if is_strava && uri.query().is_some() {
        format!("{}?[redacted]", uri.path())
    } else {
        uri.to_string()
    }
}

fn trace_request(res: &Response, latency: Duration, _span: &tracing::Span) {
    let data = res.extensions().get::<RequestData>().unwrap();

    tracing::info!(
        status = %res.status().as_u16(),
        method = %data.method,
        uri = %loggable_uri(&data.uri),
        latency = ?latency,
        size = res.size_hint().exact(),
        "response"
    );
}

/// Entry points for the fuzz targets in `fuzz/`. Only built by `cargo fuzz`.
#[cfg(fuzzing)]
pub mod fuzzing {
    use super::*;

    /// A router with every route that needs no outside service.
    pub fn router(db: Database) -> Router {
        Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: true,
                strava_webhook: false,
                strava_auth: false,
                upload: true,
                render: true,
                fetch: false,
                inspect: true,
            },
        }
        .build_router(db)
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn test_loggable_uri_leaves_out_strava_queries() {
        let logged = |uri: &str| loggable_uri(&uri.parse().unwrap());

        assert_eq!(
            logged("/strava/webhook?hub.mode=subscribe&hub.verify_token=secret"),
            "/strava/webhook?[redacted]"
        );
        // However the key is spelled.
        assert_eq!(
            logged("/strava/webhook?hub%2Everify_token=secret"),
            "/strava/webhook?[redacted]"
        );
        assert_eq!(
            logged("/strava/auth/exchange_token?state=&code=secret&scope=read"),
            "/strava/auth/exchange_token?[redacted]"
        );
        assert_eq!(logged("/strava/auth"), "/strava/auth");

        // Everything else is logged whole.
        assert_eq!(
            logged("/tile/1/2/3?filter=a%3Db&before=2026-01-01"),
            "/tile/1/2/3?filter=a%3Db&before=2026-01-01"
        );
        assert_eq!(logged("/stravaganza?code=1"), "/stravaganza?code=1");
        assert_eq!(
            logged("/fetch/garmin?lookback=3"),
            "/fetch/garmin?lookback=3"
        );
    }

    #[test]
    fn test_script_json_escapes_markup() {
        let json = serde_json::json!({ "</script><script>alert(1)</script>": "<!--" }).to_string();
        let escaped = script_json(&json);

        assert!(!escaped.contains('<'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&escaped).unwrap(),
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
        );
    }

    #[tokio::test]
    async fn test_activity_count_database_error_is_500() {
        let db = Database::memory().expect("db create");
        let conn = db.connection().expect("db connection");
        let router = Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: true,
                strava_webhook: false,
                strava_auth: false,
                upload: false,
                render: false,
                fetch: false,
                inspect: false,
            },
        }
        .build_router(db)
        .unwrap();

        let count = || async {
            let request = axum::http::Request::builder()
                .uri("/api/activity-count")
                .body(Body::empty())
                .unwrap();
            router.clone().oneshot(request).await.unwrap().status()
        };

        assert_eq!(count().await, StatusCode::OK);

        // Make every query fail.
        conn.execute("DROP TABLE activities", []).unwrap();
        assert_eq!(count().await, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn test_malformed_upload_is_rejected() {
        let router = Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: false,
                strava_webhook: false,
                strava_auth: false,
                upload: true,
                render: false,
                fetch: false,
                inspect: false,
            },
        }
        .build_router(Database::memory().expect("db create"))
        .unwrap();

        let file_field = "--X\r\nContent-Disposition: form-data; name=\"file\"; \
                          filename=\"a.fit\"\r\n\r\n";

        let mut too_large = file_field.as_bytes().to_vec();
        too_large.resize(16 * 1024 * 1024, 0);
        too_large.extend_from_slice(b"\r\n--X--\r\n");

        let cases: [(&str, Vec<u8>, StatusCode); 4] = [
            ("no parts", b"garbage".to_vec(), StatusCode::BAD_REQUEST),
            (
                "truncated in a field",
                format!("{file_field}truncated").into_bytes(),
                StatusCode::BAD_REQUEST,
            ),
            ("over body limit", too_large, StatusCode::PAYLOAD_TOO_LARGE),
            (
                "not an activity",
                format!("{file_field}junk\r\n--X--\r\n").into_bytes(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ];

        for (name, body, expected) in cases {
            let request = axum::http::Request::builder()
                .method(Method::POST)
                .uri("/upload")
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=X")
                .body(Body::from(body))
                .unwrap();

            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{name}");
        }
    }

    #[tokio::test]
    async fn test_tile_caching() {
        let db = Database::memory().expect("db create");
        let conn = db.connection().expect("db connection");
        let router = Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: true,
                strava_webhook: false,
                strava_auth: false,
                upload: false,
                render: true,
                fetch: false,
                inspect: false,
            },
        }
        .build_router(db)
        .unwrap();

        let request = axum::http::Request::builder()
            .uri("/tile/0/0/0")
            .body(Body::empty())
            .expect("tile request");

        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let etag = response.headers().get(header::ETAG).expect("to see etag");

        let request = axum::http::Request::builder()
            .uri("/tile/0/0/0")
            .header(header::IF_NONE_MATCH, etag.clone())
            .body(Body::empty())
            .expect("tile request w/ if-none-match");

        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        // now, modify the database and ensure we get a new etag
        conn.execute("INSERT INTO activities (file) VALUES (?)", ["foo"])
            .expect("to insert dummy activity");

        let request = axum::http::Request::builder()
            .uri("/tile/0/0/0")
            .header(header::IF_NONE_MATCH, etag.clone())
            .body(Body::empty())
            .expect("tile request");

        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let etag2 = response.headers().get(header::ETAG).unwrap().clone();
        assert_ne!(etag, etag2);
    }

    #[tokio::test]
    async fn test_empty_tile_as_png() {
        let router = Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: true,
                strava_webhook: false,
                strava_auth: false,
                upload: false,
                render: false,
                fetch: false,
                inspect: false,
            },
        }
        .build_router(Database::memory().expect("db create"))
        .unwrap();

        let get = async |uri: &str| {
            let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            router.clone().oneshot(request).await.unwrap()
        };

        // Nothing is stored, so every tile is empty.
        assert_eq!(get("/tile/2/1/1").await.status(), StatusCode::NO_CONTENT);

        for (uri, width) in [
            ("/tile/2/1/1?empty=png", 512),
            ("/tile/2/1/1@small?empty=png&color=blue-red", 256),
        ] {
            let response = get(uri).await;
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
            assert!(response.headers().contains_key(header::ETAG));

            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let mut reader = png::Decoder::new(std::io::Cursor::new(&body[..]))
                .read_info()
                .unwrap();
            assert_eq!(reader.info().width, width, "{uri}");
            assert_eq!(reader.info().height, width, "{uri}");

            // Every pixel is palette entry 0, which is fully transparent.
            assert_eq!(reader.info().trns.as_ref().unwrap()[0], 0);
            let mut pixels = vec![0; (width * width) as usize];
            reader.next_frame(&mut pixels).unwrap();
            assert!(pixels.iter().all(|px| *px == 0), "{uri}");
        }

        // Still an error for anything else that's wrong with the request.
        for uri in ["/tile/2/1/1?empty=gif", "/tile/2/4/0?empty=png"] {
            assert_eq!(get(uri).await.status(), StatusCode::BAD_REQUEST, "{uri}");
        }
        assert_eq!(
            get("/tile/17/1/1?empty=png").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn test_out_of_range_tile_is_rejected() {
        let router = Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: true,
                strava_webhook: false,
                strava_auth: false,
                upload: false,
                render: false,
                fetch: false,
                inspect: false,
            },
        }
        .build_router(Database::memory().expect("db create"))
        .unwrap();

        // `(uri, expected status)`. Stored zoom levels stop at 16.
        let cases = [
            ("/tile/2/3/3", StatusCode::NO_CONTENT),
            ("/tile/2/4/0", StatusCode::BAD_REQUEST),
            ("/tile/2/0/4", StatusCode::BAD_REQUEST),
            ("/tile/0/1/0", StatusCode::BAD_REQUEST),
            ("/tile/16/4294967295/4294967295", StatusCode::BAD_REQUEST),
            ("/tile/17/0/0", StatusCode::NOT_FOUND),
            ("/tile/255/0/0", StatusCode::NOT_FOUND),
            ("/tile/2/0/0@2x", StatusCode::NO_CONTENT),
            ("/tile/2/0/4@2x", StatusCode::BAD_REQUEST),
            ("/tile/2/0/0@3x", StatusCode::BAD_REQUEST),
            ("/tile/2/0/-1", StatusCode::BAD_REQUEST),
            ("/tile/256/0/0", StatusCode::BAD_REQUEST),
        ];

        for (uri, expected) in cases {
            let request = axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap();

            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{uri}");
        }
    }

    #[tokio::test]
    async fn test_property_values() {
        let db = Database::memory().expect("db create");
        let conn = db.connection().expect("db connection");
        let insert = |n: usize, start: &str, kind: &str| {
            for i in 0..n {
                conn.execute(
                    "INSERT INTO activities (file, start_time, properties) \
                     VALUES (?, ?, jsonb(?))",
                    rusqlite::params![
                        format!("{kind}-{start}-{i}"),
                        start,
                        serde_json::json!({ "activity_type": kind }).to_string()
                    ],
                )
                .unwrap();
            }
        };
        insert(2, "2021-06-01T00:00:00Z", "cycling");
        insert(3, "2022-06-01T00:00:00Z", "walking");
        insert(2, "2022-06-01T00:00:00Z", "cycling");
        for i in 0..MAX_PROPERTY_VALUES + 5 {
            conn.execute(
                "INSERT INTO activities (file, properties) VALUES (?, jsonb(?))",
                rusqlite::params![
                    format!("many-{i}"),
                    serde_json::json!({ "many": format!("v{i}") }).to_string()
                ],
            )
            .unwrap();
        }

        let router = Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: true,
                strava_webhook: false,
                strava_auth: false,
                upload: false,
                render: false,
                fetch: false,
                inspect: false,
            },
        }
        .build_router(db)
        .unwrap();

        let get = |query: &'static str| {
            let router = router.clone();
            async move {
                let request = axum::http::Request::builder()
                    .uri(format!("/api/property-values?{query}"))
                    .body(Body::empty())
                    .unwrap();
                let response = router.oneshot(request).await.unwrap();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&body).ok(),
                )
            }
        };

        let (status, body) = get("key=activity_type").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.unwrap(),
            serde_json::json!({
                "values": [
                    { "value": "cycling", "count": 4 },
                    { "value": "walking", "count": 3 },
                ],
                "truncated": false,
            })
        );

        // The same date and filter params as the tile endpoints.
        let (status, body) = get("key=activity_type&after=2022-01-01").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.unwrap()["values"],
            serde_json::json!([
                { "value": "walking", "count": 3 },
                { "value": "cycling", "count": 2 },
            ])
        );

        let (status, body) = get("key=activity_type&filter=activity_type%20%3D%20walking").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.unwrap()["values"],
            serde_json::json!([{ "value": "walking", "count": 3 }])
        );

        let (status, body) = get("key=many").await;
        let body = body.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["values"].as_array().unwrap().len(),
            MAX_PROPERTY_VALUES
        );
        assert_eq!(body["truncated"], true);

        let (status, body) = get("key=missing").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.unwrap(),
            serde_json::json!({ "values": [], "truncated": false })
        );

        // The key is a bound parameter, so SQL in it matches nothing.
        let (status, body) = get("key=x%27%20OR%20%271%27%3D%271").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.unwrap()["values"], serde_json::json!([]));

        let (status, _) = get("").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = get("key=activity_type&filter=%28").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    fn upload_router(db: Database) -> Router {
        Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: true,
                strava_webhook: false,
                strava_auth: false,
                upload: true,
                render: false,
                fetch: false,
                inspect: false,
            },
        }
        .build_router(db)
        .unwrap()
    }

    fn gpx(tracks: &[u32]) -> String {
        let mut xml = String::from("<gpx>");
        for seed in tracks {
            xml.push_str("<trk><trkseg>");
            for i in 0..10 {
                let lat = 52.5 + f64::from(*seed) * 0.01 + f64::from(i) * 0.0003;
                xml.push_str(&format!("<trkpt lat=\"{lat}\" lon=\"13.4\"></trkpt>"));
            }
            xml.push_str("</trkseg></trk>");
        }
        xml.push_str("</gpx>");
        xml
    }

    async fn upload(router: &Router, file_name: &str, content: &str) -> (StatusCode, String) {
        let body = format!(
            "--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n{content}\r\n--XX--\r\n"
        );
        let request = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/upload")
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=XX")
            .body(Body::from(body))
            .unwrap();

        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn test_upload_of_a_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite3");
        let router = upload_router(Database::new(&path).unwrap());
        let db = Database::open(&path).unwrap();

        let files = || -> Vec<String> {
            let conn = db.connection().unwrap();
            let mut stmt = conn
                .prepare("SELECT file FROM activities ORDER BY file")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let duplicates = || db.duplicate_info().unwrap();
        let ok = |message: &str| (StatusCode::OK, message.to_owned());

        assert_eq!(
            upload(&router, "a.gpx", &gpx(&[1])).await,
            ok("activity added")
        );

        // The same name again replaces it, as it always has.
        assert_eq!(
            upload(&router, "a.gpx", &gpx(&[1])).await,
            ok("activity added")
        );
        assert_eq!(files(), ["upload:a.gpx"]);
        assert!(duplicates().is_empty());

        // The same activity under another name is fine by the client, but
        // isn't stored.
        assert_eq!(
            upload(&router, "b.gpx", &gpx(&[1])).await,
            ok("duplicate activity, not added")
        );
        assert_eq!(files(), ["upload:a.gpx"]);
        let dups = duplicates();
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].file_name, "upload:b.gpx");
        assert_eq!(dups[0].duplicate_of, "upload:a.gpx");
        assert_eq!(dups[0].kind, "content");

        // A file with something new in it counts as added.
        assert_eq!(
            upload(&router, "c.gpx", &gpx(&[1, 2])).await,
            ok("activity added")
        );
        assert_eq!(files(), ["upload:a.gpx", "upload:c.gpx#2"]);
        assert_eq!(duplicates().len(), 2);

        // A file with nothing readable is still an error.
        assert_eq!(
            upload(&router, "d.gpx", "<gpx></gpx>").await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[tokio::test]
    async fn test_upload_with_fewer_tracks_removes_the_old_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite3");
        let router = upload_router(Database::new(&path).unwrap());
        let db = Database::open(&path).unwrap();

        let files = || -> Vec<String> {
            let conn = db.connection().unwrap();
            let mut stmt = conn
                .prepare("SELECT file FROM activities ORDER BY file")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let tile_rows = || -> usize {
            let conn = db.connection().unwrap();
            conn.query_row(
                "SELECT count(*) FROM activity_tiles \
                 WHERE activity_id NOT IN (SELECT id FROM activities)",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };

        // Another file whose name starts the same way must be left alone.
        upload(&router, "a.gpx.gpx", &gpx(&[8, 9])).await;
        upload(&router, "a.gpx", &gpx(&[1, 2, 3, 1])).await;
        assert_eq!(
            files(),
            [
                "upload:a.gpx",
                "upload:a.gpx#2",
                "upload:a.gpx#3",
                "upload:a.gpx.gpx",
                "upload:a.gpx.gpx#2",
            ]
        );
        assert_eq!(db.duplicate_info().unwrap().len(), 1);

        // Two tracks now: the third goes, and so does the note that the
        // fourth was a duplicate.
        upload(&router, "a.gpx", &gpx(&[4, 5])).await;
        assert_eq!(
            files(),
            [
                "upload:a.gpx",
                "upload:a.gpx#2",
                "upload:a.gpx.gpx",
                "upload:a.gpx.gpx#2",
            ]
        );
        assert!(db.duplicate_info().unwrap().is_empty());

        upload(&router, "a.gpx", &gpx(&[6])).await;
        assert_eq!(
            files(),
            ["upload:a.gpx", "upload:a.gpx.gpx", "upload:a.gpx.gpx#2"]
        );
        assert_eq!(tile_rows(), 0, "no tile rows left without an activity");
    }

    #[tokio::test]
    async fn test_upload_leaves_the_worker_thread_free() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(&dir.path().join("test.sqlite3")).unwrap();
        let router = upload_router(db);

        // This test's runtime has one thread, so the two requests take turns
        // on it. The upload is given the first turn. If it reads and stores
        // the file there, it's finished before the other request is looked
        // at. If it hands that work off, the other request is answered first.
        let order = std::sync::Mutex::new(vec![]);
        let content = gpx(&[1]);
        let upload = async {
            let (status, _) = upload(&router, "a.gpx", &content).await;
            order.lock().unwrap().push("upload");
            status
        };
        let other = async {
            let request = axum::http::Request::builder()
                .uri("/static/style.css")
                .body(Body::empty())
                .unwrap();
            let status = router.clone().oneshot(request).await.unwrap().status();
            order.lock().unwrap().push("other");
            status
        };

        let (upload_status, other_status) = tokio::join!(upload, other);
        assert_eq!(upload_status, StatusCode::OK);
        assert_eq!(other_status, StatusCode::OK);
        assert_eq!(*order.lock().unwrap(), ["other", "upload"]);
    }

    #[tokio::test]
    async fn test_upload_with_an_emptied_track_removes_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite3");
        let router = upload_router(Database::new(&path).unwrap());
        let db = Database::open(&path).unwrap();

        let files = || -> Vec<String> {
            let conn = db.connection().unwrap();
            let mut stmt = conn
                .prepare("SELECT file FROM activities ORDER BY file")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };

        upload(&router, "a.gpx", &gpx(&[1, 2, 3])).await;
        assert_eq!(
            files(),
            ["upload:a.gpx", "upload:a.gpx#2", "upload:a.gpx#3"]
        );

        // The same three tracks, but the first two have no points now. The
        // file has nothing for those keys any more, so neither does the
        // database. Track 3 keeps its key.
        let third = gpx(&[3]);
        let emptied = third.replacen(
            "<gpx>",
            "<gpx><trk><trkseg></trkseg></trk><trk><trkseg></trkseg></trk>",
            1,
        );
        let (status, _) = upload(&router, "a.gpx", &emptied).await;
        assert_eq!(status, StatusCode::OK, "{emptied}");
        assert_eq!(files(), ["upload:a.gpx#3"]);

        let orphans: usize = db
            .connection()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM activity_tiles \
                 WHERE activity_id NOT IN (SELECT id FROM activities)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0, "no tile rows left without an activity");
    }

    #[tokio::test]
    async fn test_upload_malformed() {
        let router: Router = Config {
            cors: false,
            upload_token: None,
            routes: RouteConfig {
                tiles: false,
                strava_webhook: false,
                strava_auth: false,
                upload: true,
                render: false,
                fetch: false,
                inspect: false,
            },
        }
        .build_router(Database::memory().expect("db create"))
        .unwrap();

        let oversized_file = format!(
            "--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.gpx\"\r\n\r\n{}\r\n--XX--\r\n",
            "x".repeat(16 * 1024 * 1024)
        );
        let cases = [
            (
                "--XX\r\nContent-Disposition: form-data; name=\"other\"\r\n\r\nx\r\n--XX--\r\n".to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (
                "--XX\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.gpx\"\r\n\r\npartial".to_string(),
                StatusCode::BAD_REQUEST,
            ),
            (oversized_file, StatusCode::PAYLOAD_TOO_LARGE),
        ];

        for (body, expected_status) in cases {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/upload")
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=XX")
                .body(Body::from(body))
                .expect("upload request");

            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected_status);
        }
    }
}
