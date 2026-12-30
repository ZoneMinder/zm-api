use std::sync::Arc;
use std::time::Duration;

use sea_orm::DatabaseConnection;

use crate::client::{
    database::{DatabaseClient, DatabaseClientExt},
    http::HttpClient,
};
use crate::configure::{self, env::get_env_source, AppConfig};
use crate::constant::ENV_PREFIX;
use crate::daemon::DaemonManager;
use crate::error::{AppError, AppResult};
use crate::migration::schema_check::SchemaState;
use crate::ptz::PtzManager;
use crate::service::search::SearchService;
use crate::service::synopsis::SynopsisService;
use crate::streaming::hls::HlsSessionManager;

/// Where [`AppState::for_test_with_db`] points `daemon.systemctl` and
/// `daemon.bin_path`: a path that never exists, so tests can't run the host's
/// `systemctl` or ZoneMinder scripts.
pub const TEST_NO_SUCH_BINARY: &str = "/nonexistent/zm-api-test-has-no-host-binaries";
use crate::streaming::live::LiveStreamCoordinator;
use crate::streaming::snapshot::SnapshotService;
use crate::streaming::source::SourceRouter;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub db: Arc<DatabaseClient>,
    pub http: HttpClient,
    // HLS Streaming (Phase 3)
    pub hls_session_manager: Option<Arc<HlsSessionManager>>,
    // Live Streaming Coordinator
    pub source_router: Option<Arc<SourceRouter>>,
    pub live_coordinator: Option<Arc<LiveStreamCoordinator>>,
    // Daemon Controller
    pub daemon_manager: Option<Arc<DaemonManager>>,
    // Snapshot Service
    pub snapshot_service: Option<Arc<SnapshotService>>,
    // Motion-synopsis renderer/serving
    pub synopsis_service: Option<Arc<SynopsisService>>,
    // Natural-language / semantic event search
    pub search_service: Option<Arc<SearchService>>,
    // PTZ Manager
    pub ptz_manager: Arc<PtzManager>,
    // Per-user token-revocation floors (hot-path mirror of Users.TokenMinExpiry)
    pub revocations: Arc<crate::util::revocation::TokenRevocations>,
    /// Set when ZoneMinder's schema is older than this build needs (#147):
    /// the API answers 503 with this message, and the daemons are left alone.
    pub schema_behind: Option<Arc<str>>,
    /// Wakes the media job worker when a job is queued.
    pub media_job_wake: Arc<tokio::sync::Notify>,
    /// The live event stream's hub (`GET /api/v3/events/stream`).
    pub event_hub: Arc<crate::service::event_stream::EventHub>,
    /// Live detection boxes from zm-next workers, for the subscribed streams.
    pub detection_hub: Arc<crate::service::detection_stream::DetectionHub>,
    /// Live WebRTC sessions started by a viewer's offer (WHEP).
    pub whep: Arc<crate::streaming::live::whep::WhepSessions>,
    /// Where media jobs are kept: zm-api's table if the database has it,
    /// else a file in zm-api's state directory. Decided on first use.
    pub media_job_store: crate::service::media_job_store::SharedJobStore,
    /// The redaction jobs this server is running: their progress, and how to
    /// stop them.
    pub redactions: Arc<crate::service::redact::Running>,
    /// Live WebRTC session slots, shared by WebSocket signalling and WHEP
    /// (`streaming.webrtc.max_connections`).
    pub webrtc_slots: Arc<crate::util::slots::UserSlots>,
    /// What the assistant's tool calls share, such as the places for them.
    pub assistant_calls: Arc<crate::service::assistant::Calls>,
    /// The zm-next monitors whose alarms someone turned off.
    pub alarms_held_off: Arc<crate::service::zmnext::alarm::HeldOff>,
    /// Who describes events, as this server's workers were told last. `None` until
    /// it was looked at.
    pub vision_seen: Arc<tokio::sync::Mutex<Option<crate::service::vision::Row>>>,
    /// This host's server id as ZoneMinder's own daemons and web UI work it
    /// out (`ZM_SERVER_ID`, else `ZM_SERVER_NAME` or `ZM_SERVER_HOST` looked
    /// up in `Servers`): which monitors this host's zmdc.pl runs. `None`
    /// when ZoneMinder has none, and then every monitor is local.
    pub server_id: Option<u32>,
    /// Multi-server installs: which server owns a monitor, and the client
    /// for relaying its requests there.
    pub cluster: Arc<crate::cluster::Cluster>,
    /// The record of who did what. `None` when it is switched off.
    pub audit_log: Option<Arc<crate::service::audit_log::AuditLog>>,
}

/// How long a request to another service (the search models, telemetry) may
/// take before it is given up on.
const OUTBOUND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The client for requests to other services. reqwest has no timeout unless
/// given one, so a model server that accepted a connection and then hung
/// would hold every search that reached it open for ever, each with its task
/// and connection.
fn outbound_client(timeout: std::time::Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(timeout.min(std::time::Duration::from_secs(10)))
        .timeout(timeout)
        .build()
}

impl AppState {
    pub async fn new(mut config: AppConfig) -> AppResult<Self> {
        crate::configure::server::set_public_prefix(&config.server.public_prefix)
            .map_err(|e| AppError::ConfigError(config::ConfigError::Message(e)))?;
        let db = Arc::new(DatabaseClient::build_from_config(&config).await?);

        // zm-next is on only where it is installed: `enabled = "auto"` (the
        // default) looks for the worker binary.
        let worker = config
            .daemon
            .resolve_worker_binary(&config.zmnext.worker.binary);
        let installed = worker.is_file();
        config.zmnext.resolve(installed);
        tracing::info!(
            "zm-next {} (enabled = {:?}, {} {})",
            if config.zmnext.enabled { "on" } else { "off" },
            config.zmnext.setting,
            worker.display(),
            if installed { "found" } else { "not found" }
        );
        if config.zmnext.enabled {
            let infer = config.daemon.resolve_infer_binary(&worker);
            let installed = infer.is_file();
            let hw = config.zmnext.pipeline.detect_hw.clone();
            let share = &mut config.zmnext.share_inference;
            share.resolve(&hw, installed, crate::configure::zmnext::nvidia_gpu_works);
            tracing::info!(
                "zm-next shared inference {} (enabled = {:?}, {} {})",
                if share.enabled { "on" } else { "off" },
                share.setting,
                infer.display(),
                if installed { "found" } else { "not found" }
            );
        }

        // Apply zm-api-owned migrations (additive, IF NOT EXISTS; only our own
        // tables — never ZoneMinder's). Non-fatal: a failure degrades the owned
        // features (event_synopsis, the zm-next pipeline store) rather than
        // blocking boot, since zm-api primarily reads ZoneMinder's own schema.
        //
        // A ZoneMinder schema older than this build mirrors is not upgraded
        // here: ZoneMinder's own binaries may still be the old version. zm-api
        // does without what it lacks, or, when it is too old for that, refuses
        // to serve until the operator upgrades it (#147).
        if let Err(e) = crate::util::zm_schema::load(db.as_ref()).await {
            tracing::warn!("could not look for columns missing from ZoneMinder's schema: {e}");
        }
        let schema = match crate::migration::schema_check::check(db.as_ref()).await {
            Ok(state) => state,
            Err(e) => {
                tracing::warn!("could not check the ZoneMinder schema version: {e}");
                SchemaState::Current
            }
        };
        let schema_behind: Option<Arc<str>> = match &schema {
            SchemaState::Behind { .. } => schema.explain().map(Arc::from),
            _ => None,
        };
        if let SchemaState::Older { .. } = &schema {
            tracing::warn!("{}", schema.explain().unwrap_or_default());
        }
        if let Some(msg) = &schema_behind {
            tracing::error!("{msg}. Until then the API answers 503 and capture is not touched");
        } else if let Err(e) = crate::client::database::migrate_database(db.as_ref()).await {
            tracing::warn!("zm-api owned-table migrations failed (features may degrade): {e}");
        }
        // Which Servers row this host is (None = single-server). Used by the
        // stats job and the daemon manager; resolved the way ZoneMinder's
        // own daemons do it, from zm.conf and the Servers table.
        let this_server = crate::daemon::server_id::resolve_this_server(db.as_ref()).await;
        let server_id = this_server.id;
        let shared = config.zmnext.share_inference.enabled;
        let models = &mut config.zmnext.pipeline;
        let nvidia = config.zmnext.enabled
            && crate::service::zmnext::models::nvidia_works(models, server_id);
        let nvidia_works = || nvidia;
        let mut on_gpu = models.detects_on_gpu(nvidia_works);
        if config.zmnext.enabled {
            let built_for = crate::service::zmnext::installed::backends(&worker).await;
            let render_works = crate::configure::zmnext::render_node_works;
            models.settle_detector(built_for.as_deref(), shared, nvidia_works, render_works);
            if models.software_detect {
                on_gpu = false;
                tracing::info!(
                    "zm-next detects on the processor: no GPU here works with it \
                     (detect_hw = {:?}, built for {})",
                    models.detect_hw,
                    built_for.map_or("unknown hardware".into(), |hw| hw.join(", "))
                );
            }
        }
        // Redacted copies use the model too, also where no monitor runs on zm-next.
        if (config.zmnext.enabled || worker.is_file()) && models.model_path.as_os_str().is_empty() {
            // Unknown: rather keep a model than change it.
            let in_use = crate::repo::zmnext_monitor::ever_used(db.as_ref())
                .await
                .unwrap_or(true);
            models.model_path = crate::service::zmnext::models::choose_default(
                models, &worker, server_id, on_gpu, in_use,
            );
            tracing::info!(
                "zm-next detects with {} unless a monitor has another model",
                models.model_path.display()
            );
        }
        if config.zmnext.enabled {
            if let Some(none) = crate::service::zmnext::models::no_model(models, &worker) {
                tracing::error!("{} {}", none.message, none.command.unwrap_or_default());
            }
        }
        // Stored zm-next graphs saved before secrets were split out still hold
        // them in plain text; move them into the encrypted store now.
        crate::service::zmnext::secrets::migrate_stored_graphs(
            db.as_ref(),
            &config.zmnext.secrets.key_file,
        )
        .await;

        let http = outbound_client(OUTBOUND_TIMEOUT).expect("http client");

        // Natural-language / semantic event search. Resolves its vector backend
        // (probing the DB only when enabled) and creates its schema; off by
        // default → a no-op store. Built early so the zm-next ingest can index
        // event embeddings at ingest time.
        let detection_hub = Arc::new(crate::service::detection_stream::DetectionHub::default());
        let search_service = Some(Arc::new(
            SearchService::new(http.clone(), db.clone(), config.search.clone()).await,
        ));

        let LiveServices {
            hls_session_manager,
            source_router,
            live_coordinator,
            snapshot_service,
        } = live_services(&config, &db, &search_service, &detection_hub);

        // Initialize the motion-synopsis service. Always constructed (it only
        // needs the db + config) so the endpoints can report a clear "disabled"
        // status rather than 404 when `[synopsis].enabled` is false.
        let synopsis_service = Some(Arc::new(SynopsisService::new(
            db.clone(),
            config.synopsis.clone(),
        )));
        // Hourly retention sweep of expired rendered synopses (only when enabled
        // with a finite retention window).
        if config.synopsis.enabled && config.synopsis.retention_days > 0 {
            if let Some(svc) = &synopsis_service {
                Arc::clone(svc).spawn_retention_task(Duration::from_secs(3600));
                tracing::info!(
                    "synopsis retention enabled ({} day window)",
                    config.synopsis.retention_days
                );
            }
        }

        // Plates, faces and the rest of what zm-next found go with their event
        // or when they are old enough, whether or not zm-next is still on.
        if schema_behind.is_none() {
            crate::service::zmnext::results::spawn_sweep(db.clone(), config.zmnext.results.clone());
        }

        // Native replacements for the Perl maintenance daemons. Each is
        // independently switchable and all default off, so an existing install
        // keeps running zmstats/zmaudit/zmtelemetry until the operator moves
        // over deliberately — running both at once would have them competing
        // over the same rows.
        // Which server's storage this host can read. The widest answer, so a
        // host that only matched by hostname still leaves other servers'
        // files alone.
        let storage_server = this_server.id.or(this_server.zoneminder_id);
        // On a multi-server host zmdc.pl listens on zmdc<ZM_SERVER_ID>.sock
        // (#229). A socket name set in the config is left alone.
        if config.daemon.socket_name == "zmdc.sock" {
            config.daemon.socket_name =
                crate::daemon::server_id::zmdc_socket_name(this_server.zoneminder_id);
            if this_server.zoneminder_id.is_some() {
                tracing::info!(
                    "ZoneMinder's daemon socket is {}",
                    config.daemon.socket_name
                );
            }
        }

        {
            let m = &config.maintenance;
            if m.stats.enabled {
                Arc::new(
                    crate::service::maintenance::stats::StatsService::new(
                        db.clone(),
                        m.stats.clone(),
                    )
                    .with_server_id(server_id),
                )
                .spawn();
                tracing::info!(
                    "stats maintenance enabled (every {}s) — disable zmstats.pl",
                    m.stats.interval_seconds
                );
            }
            if m.audit.enabled {
                Arc::new(
                    crate::service::maintenance::audit::AuditService::new(
                        db.clone(),
                        m.audit.clone(),
                    )
                    .with_server_id(storage_server),
                )
                .spawn();
                tracing::info!(
                    "audit maintenance enabled (every {}s, min_age {}s, dry_run {}) \
                     — disable zmaudit.pl",
                    m.audit.interval_seconds,
                    m.audit.min_age_seconds,
                    m.audit.dry_run,
                );
            }
            if m.telemetry.enabled {
                Arc::new(
                    crate::service::maintenance::telemetry::TelemetryService::new(
                        db.clone(),
                        m.telemetry.clone(),
                        http.clone(),
                    ),
                )
                .spawn();
                tracing::info!(
                    "telemetry enabled (every {}s to {}) — disable zmtelemetry.pl",
                    m.telemetry.interval_seconds,
                    m.telemetry.endpoint,
                );
            }
        }

        // Before anything that writes to it. A database that is behind has no
        // table for it, and answers no requests either.
        let mw = &config.server.middleware;
        let audit_log = if schema_behind.is_none() {
            crate::service::audit_log::AuditLog::start(
                db.clone(),
                &config.audit_log,
                crate::util::rate_limit::IpKeyExtractor::new(
                    mw.trust_proxy_headers,
                    &mw.trusted_proxies,
                ),
                storage_server,
            )
        } else {
            None
        };

        // Automatic recording-disk cleanup. Bounds per-storage usage by
        // free-space floor / age / quota so the disk can't silently fill. Off
        // by default; never stored on AppState (no handlers need it).
        if config.retention.enabled {
            let svc = Arc::new(
                crate::service::retention::RetentionService::new(
                    db.clone(),
                    config.retention.clone(),
                )
                .with_server_id(storage_server)
                .with_audit_log(audit_log.clone()),
            );
            Arc::clone(&svc).spawn();
            tracing::info!(
                "event retention enabled (every {}s, min_free {}%, max_age {}d, max_bytes {}, dry_run {})",
                config.retention.interval_seconds,
                config.retention.min_free_pct,
                config.retention.max_age_days,
                config.retention.max_bytes,
                config.retention.dry_run,
            );
        } else {
            tracing::info!("event retention disabled in configuration");
        }

        // Initialize daemon manager if enabled
        let daemon_manager = if config.daemon.enabled && !schema.allows_takeover() {
            // The supervisor's monitor queries would fail on a schema that is
            // behind and capture would stop. Supervising the daemons of a
            // ZoneMinder older than TAKEOVER_ZM_VERSION is untested.
            // Leave the daemons alone in both cases.
            tracing::error!(
                "not taking over ZoneMinder's daemons: they need a newer database than this one. \
                 Running capture daemons are left alone; if none are running, \
                 `zm-api-takeover --revert` hands supervision back to ZoneMinder"
            );
            None
        } else if config.daemon.enabled {
            tracing::info!("Daemon controller enabled, initializing manager");
            let mut manager =
                DaemonManager::with_database(config.daemon.clone(), server_id, db.clone());
            // Enable zm-next worker control (no-op unless [zmnext].enabled).
            // Synopsis-opted-in monitors get the extra export stages in their
            // generated pipeline.
            let synopsis_monitors: std::collections::HashSet<u32> = if config.synopsis.enabled {
                config.synopsis.enabled_monitors.iter().copied().collect()
            } else {
                std::collections::HashSet::new()
            };
            manager.set_zmnext(
                config.zmnext.clone(),
                config.streaming.zoneminder.socks_path.clone(),
                synopsis_monitors,
            );
            // Native [maintenance.*] jobs replace their Perl daemons; the
            // supervisor must not start both.
            manager.set_native_maintenance(crate::daemon::manager::NativeJobs::from(
                &config.maintenance,
            ));
            let manager = Arc::new(manager);
            manager.spawn_unsafe_value_report();
            if config.zmnext.enabled {
                crate::service::zmnext::status_row::StatusRows::new(
                    db.clone(),
                    manager.clone(),
                    source_router.clone(),
                )
                .spawn();
                if let Some(router) = &source_router {
                    let router = router.clone();
                    crate::service::zmnext::gpu_fallback::Watch::new(manager.clone(), router)
                        .spawn();
                }
                if config.zmnext.share_inference.falls_back() {
                    crate::service::zmnext::shared_inference::Watch::new(
                        manager.clone(),
                        source_router.clone(),
                    )
                    .spawn();
                }
            }
            Some(manager)
        } else {
            tracing::info!("Daemon controller disabled in configuration");
            None
        };

        // Initialize PTZ manager
        let ptz_manager = Arc::new(PtzManager::with_socket_dir(
            &config.streaming.zoneminder.socks_path,
        ));
        tracing::info!("PTZ manager initialized");

        // Hydrate the in-memory token revocations from the Users table so
        // that logouts, password changes and disabled accounts survive
        // restarts, then follow the table. Non-fatal: a failed read is tried
        // again shortly, and refresh tokens are still DB-checked.
        let revocations = Arc::new(crate::util::revocation::TokenRevocations::default());
        if let Err(e) = crate::service::auth::read_accounts(db.as_ref(), &revocations).await {
            tracing::warn!("failed to hydrate token revocations from Users: {e}");
        }
        crate::service::auth::follow_accounts(db.clone(), revocations.clone());
        // Off the startup path: the check costs a bcrypt verify.
        let users_db = db.clone();
        let allowed = config.server.allow_stock_password;
        tokio::spawn(async move {
            let users = match crate::repo::users::find_all(users_db.as_ref()).await {
                Ok(users) => users,
                Err(e) => return tracing::warn!("couldn't check for the default password: {e}"),
            };
            if crate::service::auth::stock_admin_login_works(&users).await {
                let reach = if allowed {
                    "server.allow_stock_password lets anyone on the network log in with it"
                } else {
                    "logins with it are refused from other machines"
                };
                tracing::warn!(
                    "the `admin` account still has ZoneMinder's default password (`admin`); \
                     {reach}. Change it: PUT /api/v3/me/password."
                );
            }
        });

        let cluster = Arc::new(crate::cluster::Cluster::new(
            this_server.zoneminder_id,
            &config.cluster,
            config.server.port,
            config.server.serves_tls(),
        ));
        Ok(Self {
            config: Arc::new(config),
            db,
            http,
            hls_session_manager,
            source_router,
            live_coordinator,
            snapshot_service,
            synopsis_service,
            search_service,
            daemon_manager,
            ptz_manager,
            revocations,
            schema_behind,
            server_id: this_server.zoneminder_id,
            cluster,
            audit_log,
            media_job_wake: Arc::new(tokio::sync::Notify::new()),
            event_hub: Default::default(),
            detection_hub,
            whep: Default::default(),
            media_job_store: Default::default(),
            redactions: Default::default(),
            webrtc_slots: Default::default(),
            assistant_calls: Default::default(),
            alarms_held_off: Default::default(),
            vision_seen: Default::default(),
        })
    }

    /// Returns a reference to the DatabaseConnection for use with Sea-ORM.
    /// This handles dereferencing the Arc<DatabaseClient> automatically.
    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    pub fn for_test_with_db(db: DatabaseConnection) -> Self {
        let mut config =
            configure::AppConfig::read(get_env_source(ENV_PREFIX)).expect("read config for test");
        // Server control runs `systemctl <action> zoneminder`, falling back to
        // `<bin_path>/zmpkg.pl`. A test must never reach the host's: on a box
        // with ZoneMinder installed it would start or stop the real service
        // (or ask the desktop user for a password). Tests that exercise the
        // fallback give themselves a fake `zmpkg.pl` in a temporary bin_path.
        config.daemon.systemctl = TEST_NO_SUCH_BINARY.into();
        config.daemon.bin_path = TEST_NO_SUCH_BINARY.into();
        // `new` settles this at startup.
        if config.zmnext.pipeline.model_path.as_os_str().is_empty() {
            config.zmnext.pipeline.model_path =
                std::path::Path::new(configure::zmnext::MODELS_DIR).join("yolo26n.onnx");
        }
        let http = crate::client::http::HttpClient::builder()
            .no_proxy()
            .build()
            .expect("http client");
        let db = std::sync::Arc::new(db);
        let synopsis_service = Some(std::sync::Arc::new(SynopsisService::new(
            db.clone(),
            config.synopsis.clone(),
        )));
        let detection_hub =
            std::sync::Arc::new(crate::service::detection_stream::DetectionHub::default());
        let search_service = Some(std::sync::Arc::new(SearchService::disabled(
            config.search.clone(),
        )));
        let ptz_manager = std::sync::Arc::new(PtzManager::with_socket_dir(
            &config.streaming.zoneminder.socks_path,
        ));
        Self {
            config: std::sync::Arc::new(config),
            db,
            http,
            hls_session_manager: None,
            source_router: None,
            live_coordinator: None,
            snapshot_service: None,
            synopsis_service,
            search_service,
            daemon_manager: None,
            ptz_manager,
            revocations: std::sync::Arc::new(crate::util::revocation::TokenRevocations::default()),
            schema_behind: None,
            server_id: None,
            cluster: std::sync::Arc::new(crate::cluster::Cluster::single()),
            // Its reads and writes would use up a mock database's answers.
            // A test that wants it sets it.
            audit_log: None,
            media_job_wake: std::sync::Arc::new(tokio::sync::Notify::new()),
            event_hub: Default::default(),
            detection_hub,
            whep: Default::default(),
            media_job_store: Default::default(),
            redactions: Default::default(),
            webrtc_slots: Default::default(),
            assistant_calls: Default::default(),
            alarms_held_off: Default::default(),
            vision_seen: Default::default(),
        }
    }

    /// Turn on live view the way [`AppState::new`] does, from this state's
    /// `config.streaming` (for tests that run against a fake zmc).
    pub fn enable_live_streaming(&mut self) {
        let live = live_services(
            &self.config,
            &self.db,
            &self.search_service,
            &self.detection_hub,
        );
        self.hls_session_manager = live.hls_session_manager;
        self.source_router = live.source_router;
        self.live_coordinator = live.live_coordinator;
        self.snapshot_service = live.snapshot_service;
    }

    /// Returns a reference to the PTZ manager
    pub fn ptz_manager(&self) -> &PtzManager {
        &self.ptz_manager
    }

    /// Spawn one ONVIF PullPoint event listener per monitor that has the ONVIF
    /// event listener enabled (`onvif_event_listener != 0`) and a usable ONVIF
    /// URL. Each listener subscribes, long-polls `PullMessages`, and translates
    /// alarm on/off notifications into ZoneMinder events, quiescing with the
    /// daemon manager on shutdown. No-op when the daemon manager is disabled.
    #[cfg(feature = "onvif-events")]
    pub async fn spawn_onvif_event_listeners(&self) {
        let Some(manager) = self.daemon_manager.clone() else {
            return;
        };
        let monitors = match crate::repo::monitors::find_all(self.db(), None).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("ONVIF event listeners: failed to load monitors: {e}");
                return;
            }
        };

        // Its own client, which doesn't follow redirects: the transport checks
        // the address it is given, and a redirect would take the request (and
        // the camera's credentials) to one it didn't check.
        let onvif_http = match reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("ONVIF event listeners: http client: {e}");
                return;
            }
        };

        let mut spawned = 0usize;
        for m in monitors {
            // A deleted monitor must not get a listener inserting events (#120).
            if m.deleted != 0 || m.onvif_event_listener == 0 || m.onvif_url.trim().is_empty() {
                continue;
            }
            // Events service endpoint = onvif_url joined with onvif_events_path.
            let events_xaddr = join_onvif_url(&m.onvif_url, &m.onvif_events_path);
            let creds = (!m.onvif_username.is_empty()).then(|| {
                crate::onvif::types::Credentials::new(
                    m.onvif_username.clone(),
                    m.onvif_password.clone(),
                )
            });
            let transport = crate::onvif::transport::OnvifTransport::new(onvif_http.clone());
            let client = crate::onvif::events::EventsClient::new(transport, events_xaddr, creds);
            let alarm_cause = m
                .onvif_alarm_text
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "ONVIF Alarm".to_string());

            crate::daemon::onvif_event_listener::spawn_monitor_event_listener(
                self.clone(),
                crate::daemon::onvif_event_listener::ListenedMonitor {
                    id: m.id,
                    name: m.name.clone(),
                    alarm_cause,
                    onvif_event_tags: m.onvif_event_tags != 0,
                },
                client,
                manager.clone(),
                crate::daemon::onvif_event_listener::OnvifEventListenerConfig::default(),
            );
            spawned += 1;
        }

        if spawned > 0 {
            tracing::info!("Spawned {spawned} ONVIF event listener(s)");
        }
    }
}

/// Join an ONVIF base URL with an events service path, tolerating an empty path
/// (returns the base) and avoiding duplicate slashes at the join.
#[cfg(feature = "onvif-events")]
fn join_onvif_url(base: &str, path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        return base.to_string();
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.to_string();
    }
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// The live view services: HLS sessions, the stream-socket router, the
/// coordinator that ties them together, and snapshots from the router.
pub struct LiveServices {
    pub hls_session_manager: Option<Arc<HlsSessionManager>>,
    pub source_router: Option<Arc<SourceRouter>>,
    pub live_coordinator: Option<Arc<LiveStreamCoordinator>>,
    pub snapshot_service: Option<Arc<SnapshotService>>,
}

/// How soon a monitor switched to or from zm-next has its events read or left.
const KEEP_EVENTS_EVERY: Duration = Duration::from_secs(5);

/// Read the events of every monitor switched to zm-next, for as long as
/// `router` lives, so recordings get their event rows with nobody watching.
fn keep_zmnext_events(router: &Arc<SourceRouter>, db: Arc<DatabaseConnection>) {
    let router = Arc::downgrade(router);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(KEEP_EVENTS_EVERY);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let ids = crate::repo::zmnext_monitor::enabled_ids(db.as_ref()).await;
            let Some(router) = router.upgrade() else {
                break;
            };
            match ids {
                Ok(ids) => router.keep_events_for(&ids).await,
                // Leave the readers as they are: losing the database for a
                // moment must not lose a worker's events too.
                Err(e) => tracing::warn!("Can't list the zm-next monitors: {e}"),
            }
        }
    });
}

/// Build the live view services from `config.streaming`, as
/// [`AppState::new`] does. Each is `None` when its part of streaming is
/// disabled. Spawns their background tasks, so call it inside a runtime.
pub fn live_services(
    config: &configure::AppConfig,
    db: &Arc<DatabaseConnection>,
    search_service: &Option<Arc<SearchService>>,
    detection_hub: &Arc<crate::service::detection_stream::DetectionHub>,
) -> LiveServices {
    // Initialize HLS session manager (Phase 3)
    let hls_session_manager = if config.streaming.hls.enabled {
        tracing::info!("HLS streaming enabled, initializing session manager");
        let manager = Arc::new(HlsSessionManager::new(
            config.streaming.hls.clone(),
            &crate::configure::server::public_path("/api/v3/live"),
        ));
        // Start the background segment-cleanup loop (previously never
        // started — its handle was dropped on the floor). See §3.1.
        manager.start_cleanup_task();
        Some(manager)
    } else {
        tracing::info!("HLS streaming disabled in configuration");
        None
    };

    // Initialize source router and live coordinator
    let (source_router, live_coordinator) = if config.streaming.enabled {
        tracing::info!("Live streaming enabled, initializing source router and coordinator");
        let mut router = SourceRouter::from_zoneminder_config(config.streaming.zoneminder.clone());

        // zm-next event ingest: the router forwards decoded monitor EVENTs
        // to a bounded channel drained by a background ingest task that
        // writes Events/Frames rows. Only wired when zm-next is enabled.
        if config.zmnext.enabled {
            let (event_tx, event_rx) =
                tokio::sync::mpsc::channel(config.zmnext.ingest.channel_capacity);
            router.set_event_sink(event_tx);
            let ingestor = crate::service::zmnext::EventIngestor::new(
                db.clone(),
                config.zmnext.ingest.clone(),
                config.synopsis.clone(),
                search_service.clone(),
            )
            .with_detection_hub(detection_hub.clone());
            tokio::spawn(ingestor.run(event_rx));
            tracing::info!("zm-next event ingest enabled");
        }

        let router = Arc::new(router);
        if config.zmnext.enabled {
            keep_zmnext_events(&router, db.clone());
        }

        // Keep configured monitors' readers hot so the first viewer skips
        // cold spin-up (pre-populated keyframe cache → instant codec + a
        // ready keyframe). No-op when the list is empty.
        router.spawn_prewarm_task(
            config.streaming.source.prewarm_monitors.clone(),
            Duration::from_secs(config.streaming.source.prewarm_interval_seconds),
        );

        let coordinator = Arc::new(LiveStreamCoordinator::new(
            Arc::clone(&router),
            hls_session_manager.clone(),
        ));
        // Reap HLS sessions abandoned by viewers who navigated away, so the
        // socket reader + segmenter don't run forever (§3.2). Disabled when
        // idle_timeout_seconds is 0.
        if let Some(hls) = &hls_session_manager {
            coordinator.start_idle_watchdog(hls.idle_timeout(), Duration::from_secs(15));
        }
        (Some(router), Some(coordinator))
    } else {
        tracing::info!("Live streaming disabled in configuration");
        if config.zmnext.enabled {
            tracing::warn!(
                "zm-next is enabled but streaming is not: zm-next monitors will record \
                 clips with no events. Set streaming.enabled = true"
            );
        }
        (None, None)
    };

    // Initialize snapshot service (reuses source router)
    let snapshot_service = source_router
        .as_ref()
        .map(|r| Arc::new(SnapshotService::with_defaults(Arc::clone(r))));

    LiveServices {
        hls_session_manager,
        source_router,
        live_coordinator,
        snapshot_service,
    }
}

#[cfg(test)]
mod outbound_tests {
    use super::*;

    /// A service that takes the connection and never answers must not hold
    /// the caller for ever.
    #[tokio::test]
    async fn a_service_that_never_answers_is_given_up_on() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Accept and hold the connection open, saying nothing.
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((conn, _)) = listener.accept().await {
                held.push(conn);
            }
        });

        let client = outbound_client(std::time::Duration::from_millis(200)).unwrap();
        let started = std::time::Instant::now();
        let err = client
            .get(format!("http://{addr}/embed"))
            .send()
            .await
            .expect_err("no answer ever comes");
        assert!(err.is_timeout(), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
