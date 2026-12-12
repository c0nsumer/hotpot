use std::backtrace::BacktraceStatus;
use std::fmt::{Debug, Display};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Result, anyhow};
use clap::{Args, Parser, Subcommand};
use time::Date;

use hotpot::activity::{ImportOptions, PropertySource};

use hotpot::db::{ActivityFilter, Database, MAX_FETCH_LOOKBACK_DAYS};
use hotpot::export::ExportOptions;
use hotpot::external::garmin::{GarminAuth, GarminClient};
use hotpot::external::intervals_icu::{IntervalsIcuAuth, IntervalsIcuClient};
use hotpot::filter::PropertyFilter;
use hotpot::raster::{LinearGradient, PINKISH};
use hotpot::tile::WebMercatorViewport;
use hotpot::tile::{LngLat, Tile};

pub use hotpot::*;

/// Largest width or height, in pixels, of an image from `tile` or `render`.
const MAX_RENDER_SIZE: u32 = 1 << 16;

#[derive(Subcommand)]
enum Commands {
    /// Query information about activities currently stored in the database.
    Activities(ActivitiesCmdArgs),

    /// Import activities from GPX, TCX, and FIT files.
    ///
    /// Imports will be deduplicated (based on file name), so it's safe to run
    /// this twice on the same directory.
    Import(ImportCmdArgs),

    /// Render a single XYZ tile as a PNG.
    Tile(TileCmdArgs),

    /// Render an arbitrary region, defined by a bounding box.
    Render(RenderCmdArgs),

    /// Export the heatmap as a PMTiles archive of raster tiles.
    ///
    /// The archive is a single static file which can be hosted anywhere or
    /// opened by PMTiles-aware map viewers, without running a tile server.
    Export(ExportCmdArgs),

    /// Start an XYZ raster tile server.
    Serve(ServeCmdArgs),

    /// Authenticate with Strava to fetch OAuth tokens for webhook.
    StravaAuth(StravaAuthCmdArgs),

    /// Fetch new activities from an external service into the database.
    Fetch(FetchCmdArgs),

    /// Add or remove areas to hide from rendered heatmaps.
    Mask(MaskCmdArgs),
}

#[derive(Args)]
struct ActivitiesCmdArgs {
    /// Select activities before this date (YYYY-MM-DD).
    #[arg(short, long, value_parser = date::try_parse)]
    before: Option<Date>,

    /// Select activities after this date (YYYY-MM-DD).
    #[arg(short, long, value_parser = date::try_parse)]
    after: Option<Date>,

    /// Filter activities by arbitrary metadata properties
    ///
    /// Examples:
    ///   activity_type in [cycling, gravel_cycling]
    ///   elev_gain > 1000 || distance > 200
    ///   "Total Duration" > 240 && has? heart_rate
    #[arg(short = 'f', long = "filter", verbatim_doc_comment)]
    filter: Option<PropertyFilter>,

    /// Print count of matching activities rather than printing them out
    #[arg(short = 'c', long = "count", default_value = "false")]
    print_count: bool,

    /// List what was skipped at import as a duplicate, rather than activities
    ///
    /// One JSON object per line: the name which was skipped, and the name,
    /// title, and start time of the identical activity which was kept.
    /// Filters do not apply.
    #[arg(long, default_value = "false")]
    duplicates: bool,
}

#[derive(Args)]
struct ImportCmdArgs {
    /// Path to activity data.
    ///
    /// Can also pass a path to a single file.
    path: PathBuf,

    /// Remove all existing activity data before importing.
    #[arg(long, default_value = "false")]
    reset: bool,

    /// Hide points within given distance (meters) of start/end of activity.
    #[arg(short, long, value_parser = clamped(0.0..))]
    trim: Option<f64>,

    /// Path to a CSV with additional activity metadata.
    ///
    /// The `filename` column contains paths (relative to the CSV file)
    /// which will assign properties to each parsed activity.
    #[arg(long)]
    join: Option<PathBuf>,

    /// Set the activity type of every activity imported in this run.
    ///
    /// This overrides the type found in the files, which is kept in the
    /// `source_activity_type` property. A `--join` CSV row with its own
    /// `activity_type` wins over this. Known spellings are stored under
    /// their standard name (`Ride` as `cycling`), anything else as given.
    ///
    /// Activities which are already imported are skipped, and keep the
    /// type they have.
    #[arg(long, value_name = "TYPE", value_parser = parse_activity_type)]
    activity_type: Option<String>,

    /// Also skip activities which are the same recording as one already
    /// imported, but not point for point (eg: a FIT file and a GPX export
    /// made from it).
    ///
    /// Two activities match if they start and end at the same second and
    /// place, are the same length, and pass through the same places. Exact
    /// copies are always skipped, with or without this.
    ///
    /// Like `--trim`, the choice is stored, and applies to later imports,
    /// uploads, and fetches. Turn it off with `--near-duplicates=false`.
    #[arg(
        long,
        value_name = "BOOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    near_duplicates: Option<bool>,

    /// Import virtual and indoor activities rather than skipping them.
    ///
    /// They get the property `virtual: true`, so a filter can select them
    /// (`virtual = true`) or leave them out (`virtual != true`).
    #[arg(long, default_value = "false")]
    keep_virtual: bool,
}

fn parse_activity_type(value: &str) -> Result<String, String> {
    match value.trim() {
        "" => Err("activity type can't be empty".to_owned()),
        ty => Ok(ty.to_owned()),
    }
}

#[derive(Args)]
struct TileCmdArgs {
    /// Tile to render, in "z/x/y" format.
    zxy: Tile,

    /// Select activities before this date (YYYY-MM-DD).
    #[arg(short, long, value_parser = date::try_parse)]
    before: Option<Date>,

    /// Select activities after this date (YYYY-MM-DD).
    #[arg(short, long, value_parser = date::try_parse)]
    after: Option<Date>,

    /// Filter activities by arbitrary metadata properties
    ///
    /// Examples:
    ///   activity_type in [cycling, gravel_cycling]
    ///   elev_gain > 1000 || distance > 200
    ///   "Total Duration" > 240 && has? heart_rate
    #[arg(short, long, verbatim_doc_comment)]
    filter: Option<PropertyFilter>,

    /// Custom color gradient to use for heatmap.
    ///
    /// Represented as a string of threshold values and colors, separated
    /// by `;`. Colors may be written as `RGB`, `RRGGBB`, or `RRGGBBAA`
    ///
    /// For example: `0:001122;25:789;50:334455;75:ffffff33`
    #[arg(short, long)]
    gradient: Option<LinearGradient>,

    /// Width of output image in pixels.
    #[arg(short, long, default_value = "1024", value_parser = clamped(1u32..=MAX_RENDER_SIZE))]
    width: u32,

    /// Path to output image.
    #[arg(short, long, default_value = "tile.png")]
    output: PathBuf,
}

#[derive(Args)]
struct RenderCmdArgs {
    /// Coordinates in order of "west,south,east,north"
    ///
    /// Use a tool like https://boundingbox.klokantech.com/ to generate.
    #[arg(long = "bounds")]
    viewport: WebMercatorViewport,

    /// Width of output image in pixels.
    #[arg(short, long, default_value = "2048", value_parser = clamped(1u32..=MAX_RENDER_SIZE))]
    width: u32,

    /// Height of output image in pixels. If unset, will be derived from aspect
    /// ratio of given bounds.
    #[arg(short = 'H', long, value_parser = clamped(1u32..=MAX_RENDER_SIZE))]
    height: Option<u32>,

    /// Select activities before this date (YYYY-MM-DD).
    #[arg(short, long, value_parser = date::try_parse)]
    before: Option<Date>,

    /// Select activities after this date (YYYY-MM-DD).
    #[arg(short, long, value_parser = date::try_parse)]
    after: Option<Date>,

    /// Filter activities by arbitrary metadata properties
    ///
    /// Examples:
    ///   activity_type in [cycling, gravel_cycling]
    ///   elev_gain > 1000 || distance > 200
    ///   "Total Duration" > 240 && has? heart_rate
    #[arg(short = 'f', long = "filter", verbatim_doc_comment)]
    filter: Option<PropertyFilter>,

    /// Custom color gradient to use for heatmap.
    ///
    /// Represented as a string of threshold values and colors, separated
    /// by `;`. Colors may be written as `RGB`, `RRGGBB`, or `RRGGBBAA`
    ///
    /// For example: `0:001122;25:789;50:334455;75:ffffff33`
    #[arg(short, long)]
    gradient: Option<LinearGradient>,

    /// Path to output image.
    #[arg(short, long, default_value = "tile.png")]
    output: PathBuf,
}

#[derive(Args)]
struct ExportCmdArgs {
    /// Path to output PMTiles archive.
    output: PathBuf,

    /// Lowest zoom level to export.
    #[arg(long, default_value = "0")]
    min_zoom: u8,

    /// Highest zoom level to export. Defaults to the highest zoom level
    /// stored in the database.
    #[arg(long)]
    max_zoom: Option<u8>,

    /// Only export tiles within these coordinates, in order of
    /// "west,south,east,north". Defaults to everything.
    #[arg(long = "bounds")]
    viewport: Option<WebMercatorViewport>,

    /// Width of each tile in pixels (256, 512, or 1024).
    #[arg(short = 's', long, default_value = "512")]
    tile_size: u32,

    /// Select activities before this date (YYYY-MM-DD).
    #[arg(short, long, value_parser = date::try_parse)]
    before: Option<Date>,

    /// Select activities after this date (YYYY-MM-DD).
    #[arg(short, long, value_parser = date::try_parse)]
    after: Option<Date>,

    /// Filter activities by arbitrary metadata properties
    ///
    /// Examples:
    ///   activity_type in [ride, "gravel ride"]
    ///   elev_gain > 1000 || distance > 200
    ///   "Total Duration" > 240 && has? heart_rate
    #[arg(short = 'f', long = "filter", verbatim_doc_comment)]
    filter: Option<PropertyFilter>,

    /// Color gradient to use for heatmap.
    ///
    /// Either the name of a preset (such as `orange` or `pinkish`), or a
    /// string of threshold values and colors, separated by `;`. Colors may be
    /// written as `RGB`, `RRGGBB`, or `RRGGBBAA`
    ///
    /// For example: `0:001122;25:789;50:334455;75:ffffff33`
    #[arg(short, long, value_parser = parse_gradient_or_preset)]
    gradient: Option<LinearGradient>,

    /// Name of the tileset, stored in the archive's metadata.
    #[arg(long, default_value = "hotpot")]
    name: String,

    /// Description of the tileset, stored in the archive's metadata.
    #[arg(long)]
    description: Option<String>,

    /// Attribution to show on the map, stored in the archive's metadata.
    #[arg(long)]
    attribution: Option<String>,
}

fn parse_gradient_or_preset(value: &str) -> Result<LinearGradient> {
    match raster::preset(value) {
        Some(preset) => Ok(preset.gradient.clone()),
        None => LinearGradient::from_str(value)
            .map_err(|err| anyhow!("{err}, and no preset has this name")),
    }
}

#[derive(Args)]
struct ServeCmdArgs {
    /// Host to listen on.
    #[arg(short = 'H', long, default_value = "127.0.0.1")]
    host: String,

    /// Port to listen on.
    #[arg(short, long, default_value = "8080")]
    port: u16,

    /// Allow uploading new activities via `/upload` endpoint.
    ///
    /// Remember to set `HOTPOT_UPLOAD_TOKEN` environment variable.
    #[arg(long, default_value = "false")]
    upload: bool,

    /// Allow exporting arbitrary viewports as images via `/render`
    /// endpoint.
    #[arg(long, default_value = "false")]
    render: bool,

    /// Allow looking up activities near a point via `/api/activities/inspect`
    /// endpoint.
    #[arg(long, default_value = "false")]
    inspect: bool,

    /// Enables `/fetch/:source` for pulling new activities from configured
    /// external sources.
    #[arg(long, default_value = "false")]
    fetch: bool,

    /// Enable Strava activity webhook
    ///
    /// Use `strava-auth` subcommand to grab OAuth tokens.
    #[arg(long, default_value = "false")]
    strava_webhook: bool,

    /// Allow cross origin requests (use CORS headers)
    #[arg(long, default_value = "false")]
    cors: bool,
}

#[derive(Args)]
struct StravaAuthCmdArgs {
    /// Host to listen on
    #[arg(short = 'H', long, default_value = "127.0.0.1")]
    host: String,

    /// Port to listen on
    #[arg(short, long, default_value = "8080")]
    port: u16,
}

#[derive(Args)]
struct FetchCmdArgs {
    /// Number of days to look back for new activities.
    #[arg(short, long, default_value = "30",  global = true, value_parser = clamped(1u32..=MAX_FETCH_LOOKBACK_DAYS))]
    lookback: u32,

    #[command(subcommand)]
    source: FetchSource,
}

#[derive(Subcommand)]
enum FetchSource {
    /// Fetch new activities from intervals.icu.
    ///
    /// Requires the `INTERVALS_ICU_API_KEY` environment variable.
    IntervalsIcu,

    /// Fetch new activities from the Garmin Connect Personal API.
    ///
    /// Requires the `GARMIN_API_KEY` environment variable.
    Garmin,
}

#[derive(Args)]
struct MaskCmdArgs {
    #[command(subcommand)]
    action: Option<MaskAction>,
}

#[derive(Subcommand)]
enum MaskAction {
    /// Add a hidden (masked) area
    Add {
        /// Name for this area
        name: String,

        /// Center coordinates as "latitude,longitude" in decimal degrees
        #[arg(short, long, value_parser = LngLat::from_latlng_str)]
        latlng: LngLat,

        /// Radius in meters
        #[arg(short, long, default_value = "500", value_parser = clamped(1.0..))]
        radius: f64,
    },

    List,

    /// Remove a mask by name.
    Remove {
        /// Name of the mask to remove
        name: String,
    },
}

#[derive(Args)]
struct GlobalOpts {
    /// Path to database
    #[arg(
        short = 'D',
        long = "db",
        default_value = "./hotpot.sqlite3",
        conflicts_with = "in_memory"
    )]
    db_path: PathBuf,

    /// Create an in-memory database (data won't be persisted)
    #[arg(action, long, conflicts_with = "db_path")]
    in_memory: bool,

    /// Enable verbose logging
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Parser)]
#[command(author, version = env!("VERSION_STRING"), about)]
struct Opts {
    #[clap(flatten)]
    global: GlobalOpts,

    /// Subcommand
    #[command(subcommand)]
    cmd: Commands,
}

impl GlobalOpts {
    fn database_ro(&self) -> anyhow::Result<Database> {
        if self.in_memory {
            Err(anyhow!(
                "in-memory database is not supported for read-only operations"
            ))
        } else {
            Database::open(&self.db_path)
        }
    }

    /// Refuse to write a command's output over the database. The output file
    /// is created (and so emptied) before anything is written to it.
    fn check_output_path(&self, output: &Path) -> anyhow::Result<()> {
        let (Ok(db), Ok(output)) = (
            std::fs::canonicalize(&self.db_path),
            std::fs::canonicalize(output),
        ) else {
            // One of the two doesn't exist, so they can't be the same file.
            return Ok(());
        };

        let is_database_file = ["", "-wal", "-shm"].iter().any(|suffix| {
            let mut path = db.clone().into_os_string();
            path.push(suffix);
            output.as_os_str() == path
        });
        if is_database_file {
            anyhow::bail!("output path is the database: {}", output.display());
        }

        Ok(())
    }

    fn database(&self) -> anyhow::Result<Database> {
        if self.in_memory {
            tracing::warn!("using empty in-memory DB, data will not be persisted");
            Database::memory()
        } else {
            Database::new(&self.db_path)
        }
    }
}

fn clamped<T, R>(range: R) -> impl Fn(&str) -> Result<T, String> + Clone + Send + Sync + 'static
where
    T: FromStr<Err: Display> + PartialOrd + Into<f64> + Copy + Send + Sync + 'static,
    R: RangeBounds<T> + Debug + Clone + Send + Sync + 'static,
{
    move |input| {
        let value: T = input.parse().map_err(|err: T::Err| err.to_string())?;
        if !value.into().is_finite() {
            return Err("must be finite".to_string());
        }
        if !range.contains(&value) {
            return Err(format!("must be in range {range:?}"));
        }
        Ok(value)
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("[ERROR] {:?}", err);
        let bt = err.backtrace();
        if bt.status() == BacktraceStatus::Captured {
            eprintln!("{}", bt);
        }
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let opts = Opts::parse();

    tracing_subscriber::fmt()
        .compact()
        .with_writer(std::io::stderr)
        .with_max_level(if opts.global.verbose {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        })
        .init();

    match opts.cmd {
        Commands::Activities(args) => command_activity_info(opts.global, args)?,
        Commands::Export(args) => command_export(opts.global, args)?,
        Commands::Fetch(args) => command_fetch(opts.global, args)?,
        Commands::Import(args) => command_import_activities(opts.global, args)?,
        Commands::Mask(args) => command_mask(opts.global, args)?,
        Commands::Render(args) => command_render_view(opts.global, args)?,
        Commands::Serve(args) => command_serve(opts.global, args)?,
        Commands::StravaAuth(args) => command_strava_auth(opts.global, args)?,
        Commands::Tile(args) => command_render_tile(opts.global, args)?,
    };

    Ok(())
}

fn command_activity_info(global: GlobalOpts, args: ActivitiesCmdArgs) -> Result<()> {
    let ActivitiesCmdArgs {
        before,
        after,
        filter,
        print_count,
        duplicates,
    } = args;
    let db = global.database_ro()?;

    if duplicates {
        let info = db.duplicate_info()?;
        if print_count {
            println!("{}", info.len());
        } else {
            for dup in info {
                println!("{}", serde_json::to_string(&dup)?);
            }
        }
        return Ok(());
    }

    let filter = ActivityFilter::new(before, after, filter);

    if print_count {
        let num_activities = db.activity_count(&filter)?;
        println!("{}", num_activities);
    } else {
        for info in db.activity_info(&filter)? {
            println!("{}", serde_json::to_string(&info)?);
        }
    }
    Ok(())
}

fn command_import_activities(global: GlobalOpts, args: ImportCmdArgs) -> Result<()> {
    let ImportCmdArgs {
        path,
        reset,
        join,
        trim,
        activity_type,
        keep_virtual,
        near_duplicates,
    } = args;
    let db = global.database()?;
    let mut config = db.load_config()?;

    if let Some(trim) = trim {
        config.trim_dist = trim;
        db.save_config(&config)?;
    }

    if let Some(near_duplicates) = near_duplicates {
        config.near_duplicates = near_duplicates;
        db.save_config(&config)?;
    }

    let prop_source = join
        .map(|csv| PropertySource::from_csv(&csv))
        .transpose()?
        .unwrap_or_default();

    if reset {
        db.reset_activities()?;
    }

    // Use absolute path for imports to dedupe more effectively
    let path = path
        .canonicalize()
        .map_err(|err| anyhow!("{:?} {}", path, err))?;

    let options = ImportOptions {
        keep_virtual,
        activity_type,
    };
    activity::import_path(&path, &db, &config, &prop_source, &options)?;
    Ok(())
}

fn command_render_tile(global: GlobalOpts, args: TileCmdArgs) -> Result<()> {
    let TileCmdArgs {
        zxy,
        width,
        output,
        filter,
        before,
        after,
        gradient,
    } = args;
    global.check_output_path(&output)?;
    let db = global.database_ro()?;
    let config = db.load_config()?;
    let mut file = BufWriter::new(File::create(output)?);

    let filter = ActivityFilter::new(before, after, filter);
    let gradient = gradient.unwrap_or_else(|| PINKISH.gradient.clone());
    let png = match raster::rasterize_tile(zxy, width, &filter, &db, &config)? {
        Some(raster) => raster.encode_png(&gradient),
        None => raster::encode_empty_png(width, width, &gradient),
    };
    file.write_all(&png)?;

    Ok(())
}

fn command_render_view(global: GlobalOpts, args: RenderCmdArgs) -> Result<()> {
    let RenderCmdArgs {
        viewport,
        width,
        height,
        before,
        after,
        filter,
        gradient,
        output,
    } = args;
    global.check_output_path(&output)?;
    let db = global.database_ro()?;
    let config = db.load_config()?;
    let filter = ActivityFilter::new(before, after, filter);
    let gradient = gradient.unwrap_or_else(|| PINKISH.gradient.clone());
    let mut file = BufWriter::new(File::create(output)?);

    // If height isn't given, maintain the viewport's aspect ratio
    let height = height.unwrap_or_else(|| {
        let aspect_ratio = viewport.height() / viewport.width();
        let scaled_height = aspect_ratio * width as f64;

        // Ensure extreme aspect ratios don't end up with a zero-height image,
        // or one taller than `--height` itself allows.
        scaled_height.clamp(1.0, MAX_RENDER_SIZE as f64) as u32
    });

    let png = raster::render_view(viewport, &gradient, width, height, &filter, &db, &config)?;
    file.write_all(&png)?;
    Ok(())
}

fn command_export(global: GlobalOpts, args: ExportCmdArgs) -> Result<()> {
    let ExportCmdArgs {
        output,
        min_zoom,
        max_zoom,
        viewport,
        tile_size,
        before,
        after,
        filter,
        gradient,
        name,
        description,
        attribution,
    } = args;
    global.check_output_path(&output)?;
    let db = global.database_ro()?;
    let config = db.load_config()?;
    let filter = ActivityFilter::new(before, after, filter);
    let opts = ExportOptions {
        min_zoom: Some(min_zoom),
        max_zoom,
        tile_size,
        bounds: viewport,
        gradient: gradient.unwrap_or_else(|| PINKISH.gradient.clone()),
        name,
        description,
        attribution,
    };

    let summary = export::export_pmtiles(&output, &opts, &filter, &db, &config)?;
    println!(
        "Exported {} tiles to {}",
        summary.tile_count(),
        output.display()
    );
    Ok(())
}

fn command_serve(global: GlobalOpts, args: ServeCmdArgs) -> Result<()> {
    let ServeCmdArgs {
        host,
        port,
        upload,
        render,
        inspect,
        fetch,
        strava_webhook,
        cors,
    } = args;
    let db = global.database()?;

    let addr = format!("{}:{}", host, port).parse()?;
    let routes = web::RouteConfig {
        strava_webhook,
        upload,
        render,
        inspect,
        fetch,
        tiles: true,
        strava_auth: false,
    };

    let config = web::Config {
        cors,
        routes,
        upload_token: std::env::var("HOTPOT_UPLOAD_TOKEN").ok(),
    };

    web::run_blocking(addr, db, config)
}

fn command_strava_auth(global: GlobalOpts, args: StravaAuthCmdArgs) -> Result<()> {
    let StravaAuthCmdArgs { host, port } = args;
    let db = global.database()?;
    let addr = format!("{}:{}", host, port).parse()?;
    let routes = web::RouteConfig {
        strava_auth: true,
        tiles: false,
        strava_webhook: false,
        upload: false,
        render: false,
        fetch: false,
        inspect: false,
    };

    let config = web::Config {
        routes,
        cors: false,
        upload_token: None,
    };

    println!(
        "==============================\
        \nOpen http://{}/strava/auth in your browser.\
        \n==============================",
        addr
    );
    web::run_blocking(addr, db, config)
}

fn command_fetch(global: GlobalOpts, args: FetchCmdArgs) -> Result<()> {
    let db = global.database()?;
    let db_config = db.load_config()?;
    let rt = tokio::runtime::Runtime::new()?;

    let lookback = args.lookback;
    let (summary, source) = match args.source {
        FetchSource::IntervalsIcu => {
            let auth = IntervalsIcuAuth::from_env()
                .ok_or_else(|| anyhow!("INTERVALS_ICU_API_KEY environment variable is not set"))?;
            let client = IntervalsIcuClient::new(&auth);
            let summary = rt.block_on(client.fetch(&db, &db_config, lookback))?;
            (summary, "intervals.icu")
        }
        FetchSource::Garmin => {
            let auth = GarminAuth::from_env()
                .ok_or_else(|| anyhow!("GARMIN_API_KEY environment variable is not set"))?;
            let summary =
                rt.block_on(GarminClient::fetch_with(&auth, &db, &db_config, lookback))?;
            (summary, "Garmin")
        }
    };

    println!("Fetched {} new activities from {source}", summary.added);

    // What was fetched is stored, and the rest is tried again next time. But
    // whoever runs this from cron should hear that there is a rest.
    if summary.failed > 0 {
        return Err(anyhow!(
            "{} activities from {source} could not be fetched",
            summary.failed
        ));
    }
    Ok(())
}

fn command_mask(global: GlobalOpts, args: MaskCmdArgs) -> Result<()> {
    match args.action.unwrap_or(MaskAction::List) {
        MaskAction::Add {
            name,
            latlng,
            radius,
        } => {
            let db = global.database()?;
            let mut config = db.load_config()?;

            let mask = db::ActivityMask {
                name: name.clone(),
                lat: latlng.0.y(),
                lng: latlng.0.x(),
                radius,
            };

            // Overwrite existing mask with same name if one exists
            if let Some(existing) = config.activity_mask.iter_mut().find(|m| m.name == name) {
                println!("Replaced existing mask: {}", existing);
                *existing = mask.clone();
            } else {
                config.activity_mask.push(mask.clone());
            }

            db.save_config(&config)?;
            println!("Created masked area: {}", mask);
        }

        MaskAction::Remove { name } => {
            let db = global.database()?;
            let mut config = db.load_config()?;
            let index = config
                .activity_mask
                .iter()
                .position(|m| m.name == name)
                .ok_or_else(|| anyhow::anyhow!("no such activity mask '{}'", name))?;
            config.activity_mask.remove(index);
            db.save_config(&config)?;
            println!("Removed masked area '{}'", name);
        }

        MaskAction::List => {
            let db = global.database_ro()?;
            let config = db.load_config()?;

            if config.activity_mask.is_empty() {
                println!("No masked areas added yet");
            }

            for m in config.activity_mask.iter() {
                println!("  {}", m);
            }
        }
    }

    Ok(())
}
