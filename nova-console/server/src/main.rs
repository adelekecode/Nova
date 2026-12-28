//! The server behind Nova Console: accounts, databases, and the public API. The website is in `../web`.

mod account;
mod activity;
mod admin;
mod alerts;
mod answers;
mod assistant;
mod auth;
mod backup;
mod billing;
mod cache;
mod channels;
mod claude;
mod command;
mod config;
mod damage;
mod dashboards;
mod databases;
mod db;
mod demo;
mod design;
mod ending;
mod error;
mod gateway;
mod history;
mod instances;
mod jobs;
mod limits;
mod live;
mod messages;
mod news;
mod overview;
mod reports;
mod restore;
mod room;
mod sample;
mod secret;
mod slow;
mod space;
mod storage;
mod time;
mod together;
mod usage;

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use axum::{
    Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderName, HeaderValue, Method, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post, put},
};
use tokio::signal::unix::{SignalKind, signal};
use tower_http::{
    compression::CompressionLayer, decompression::RequestDecompressionLayer,
    set_header::SetResponseHeaderLayer,
};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use config::Config;
use error::ApiError;
use instances::{Instances, SYSTEM};
use limits::MOST;
use together::together;

/// Each reads its files and its log, so many at once would only compete for the disk.
const STARTS_AT_ONCE: usize = 4;

/// What every request can use.
pub struct App {
    config: Config,
    postgres: deadpool_postgres::Pool,
    cache: cache::Cache,
    instances: Arc<Instances>,
    samples: sample::Samples,
    demo: demo::Demo,
    http: reqwest::Client,
    jobs: jobs::Jobs,
    activity: activity::Activity,
    place: storage::Place,
    started_at: i64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "nova_console=info".into()),
        )
        .init();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.first().map(String::as_str) {
        Some("backup") => return backup::by_hand(&arguments[1..]).await,
        Some("restore") => return restore::by_hand(&arguments[1..]).await,
        _ => {}
    }
    let config = Config::load()?;
    let (answers, memory) = room::choose();
    let answers = config.answers_memory_bytes.unwrap_or(answers);
    room::set(answers);
    match memory {
        Some(memory) => info!(
            "answers can use {} of the {} MiB of memory here",
            answers >> 20,
            memory >> 20
        ),
        None => info!("answers can use {} MiB of memory", answers >> 20),
    }
    let postgres = db::connect(&config.database_url, config.database_ca_file.as_deref()).await?;
    let cache = cache::Cache::load(&postgres)
        .await
        .context("can't read the keys and sign-ins")?;
    let instances = Instances::new(&config.nova_server, &config.data_dir).await?;
    instances
        .start_new(SYSTEM)
        .await
        .context("the console's own database didn't start")?;
    let http = reqwest::Client::builder()
        .user_agent("nova-console")
        .timeout(Duration::from_secs(15))
        .build()?;
    let (activity, told) = activity::Activity::new();
    let app = Arc::new(App {
        config,
        postgres,
        cache,
        instances: Arc::clone(&instances),
        samples: sample::Samples::default(),
        demo: demo::Demo::default(),
        http,
        jobs: jobs::Jobs::default(),
        activity,
        place: storage::find(instances.root()),
        started_at: time::now(),
    });
    tokio::spawn(activity::keep(Arc::clone(&app), told));
    // From now on, a database starts with the limits of its owner's plan.
    let plans = Arc::downgrade(&app);
    instances.find_plans_with(move |database| {
        plans.upgrade().map_or(limits::Plan::Free, |app| {
            app.cache.plan_of_database(database)
        })
    });
    match &app.config.billing {
        None => info!(
            "nothing can be bought: BACHS_API_KEY, BACHS_WEBHOOK_SECRET and BACHS_PRO_MONTHLY are not set"
        ),
        Some(billing) if billing.discord.is_none() => {
            info!("billing events aren't told on Discord: DISCORD_BILLING_WEBHOOK is not set");
        }
        Some(_) => {}
    }
    if app.config.github.is_none() {
        warn!("nobody can sign in: GITHUB_CLIENT_ID and GITHUB_CLIENT_SECRET are not set");
    }
    if let Some(admins) = &app.config.admins {
        info!(github_ids = ?admins.github_ids, "the admin site is at {}", admins.origin());
    }
    if app.config.claude.is_none() {
        info!("there is no assistant: ANTHROPIC_API_KEY is not set");
    }
    let is_kept = storage::tell(
        app.place,
        app.instances.root(),
        app.config.backups.is_some(),
    );
    // Before anything can start a database, as starting one without its files makes it an empty one.
    let lost = restore::find_lost(&app)
        .await
        .context("can't compare the databases with their files")?;
    tokio::spawn(start_databases(Arc::clone(&app)));
    tokio::spawn(restore::bring_back(Arc::clone(&app), lost, is_kept));
    tokio::spawn(cache::keep(Arc::clone(&app)));
    tokio::spawn(backup::keep(Arc::clone(&app)));
    tokio::spawn(alerts::keep(Arc::clone(&app)));
    tokio::spawn(messages::keep(Arc::clone(&app)));
    tokio::spawn(usage::record(Arc::clone(&app)));

    let listener = tokio::net::TcpListener::bind(app.config.listen)
        .await
        .with_context(|| format!("can't listen on {}", app.config.listen))?;
    info!(
        "ready at {}, for the website at {}",
        app.config.listen,
        app.config.web_origin()
    );
    let (mut interrupt, mut terminate) = (
        signal(SignalKind::interrupt())?,
        signal(SignalKind::terminate())?,
    );
    let stopped = async move {
        tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
    };
    axum::serve(slow::Impatient(listener), router(Arc::clone(&app)))
        .with_graceful_shutdown(stopped)
        .await?;
    info!("stopping all databases");
    app.activity.finish().await;
    let _ = usage::store(&instances).await;
    let _ = app.cache.store(&app.postgres).await;
    // Both can take a while, and the platform doesn't wait for long.
    tokio::join!(instances.stop_all(), messages::finish());
    Ok(())
}

/// Starts all databases that were running when the console stopped.
async fn start_databases(app: Arc<App>) {
    let ids = async {
        let client = app.postgres.get().await?;
        let rows = client
            .query("SELECT id FROM databases WHERE is_running", &[])
            .await?;
        anyhow::Ok(rows.iter().map(|row| row.get(0)).collect::<Vec<Uuid>>())
    };
    match ids.await {
        // A failure is logged, and the console shows it to the owner.
        Ok(ids) => {
            // One after the other, the last ones would be away for long after every new version of the console.
            // Those that wait for a backup start once it is there.
            let ids: Vec<Uuid> = ids
                .into_iter()
                .filter(|id| !app.instances.is_lost(*id))
                .collect();
            app.instances.announce(&ids);
            // Whichever has no folder now was only just created.
            let starts = ids.into_iter().map(|id| app.instances.start_new(id));
            together(STARTS_AT_ONCE, starts.collect()).await;
        }
        Err(error) => warn!(
            error = format!("{error:#}"),
            "can't read which databases to start"
        ),
    }
}

fn router(app: Arc<App>) -> Router {
    let console = Router::new()
        .route("/session", get(auth::session).delete(auth::sign_out))
        .route("/databases", get(databases::list).post(databases::create))
        .route("/databases/glance", get(overview::glance))
        .route(
            "/databases/{id}",
            get(databases::get)
                .patch(databases::rename)
                .delete(databases::delete),
        )
        .route("/databases/{id}/start", post(databases::start))
        .route("/databases/{id}/stop", post(databases::stop))
        .route("/databases/{id}/start-empty", post(databases::start_empty))
        .route("/databases/{id}/loss-seen", post(databases::see_loss))
        .route("/databases/{id}/sample", post(databases::add_sample))
        .route("/databases/{id}/metrics", get(databases::metrics))
        .route(
            "/databases/{id}/metrics/{metric}/labels",
            get(databases::labels),
        )
        .route("/databases/{id}/query", post(databases::query))
        .route("/databases/{id}/command", post(databases::run))
        .route("/databases/{id}/assistant", post(assistant::ask))
        .route("/databases/{id}/design", post(design::design))
        .route("/jobs/{job}", get(jobs::show))
        .route("/databases/{id}/live", get(live::watch))
        .route(
            "/databases/{id}/points",
            // The limit for the size of a request counts after this, so a small body can't become a huge one.
            post(databases::import).layer(RequestDecompressionLayer::new()),
        )
        .route(
            "/databases/{id}/saved",
            get(dashboards::saved).post(dashboards::save),
        )
        .route("/databases/{id}/saved/{query}", delete(dashboards::forget))
        .route(
            "/databases/{id}/dashboards",
            get(dashboards::list).post(dashboards::create),
        )
        .route(
            "/databases/{id}/dashboards/{dashboard}",
            put(dashboards::change).delete(dashboards::delete),
        )
        .route(
            "/databases/{id}/dashboards/{dashboard}/answers",
            get(dashboards::answers),
        )
        .route("/databases/{id}/overview", get(overview::show))
        .route("/databases/{id}/activity", get(activity::show))
        .route("/account/deletion", post(account::ask))
        .route("/channels", get(channels::list).post(channels::create))
        .route("/channels/{channel}", delete(channels::delete))
        .route("/channels/{channel}/test", post(channels::test))
        .route(
            "/databases/{id}/alerts",
            get(alerts::list).post(alerts::create),
        )
        .route("/databases/{id}/alerts/preview", post(alerts::preview))
        .route(
            "/databases/{id}/alerts/{alert}",
            put(alerts::change).delete(alerts::delete),
        )
        .route("/billing", get(billing::show))
        .route("/billing/checkout", post(billing::checkout))
        .route("/billing/portal", post(billing::portal))
        .route("/billing/ending", get(ending::show))
        .route(
            "/databases/{id}/keys",
            get(databases::keys).post(databases::create_key),
        )
        .route("/databases/{id}/keys/{key}", delete(databases::delete_key))
        .fallback(async || ApiError::not_found())
        .layer(middleware::from_fn_with_state(
            Arc::clone(&app),
            only_from_the_website,
        ));
    // Apart from the console, so that neither can be used with the other's session.
    let admin = Router::new()
        .route("/session", get(admin::session).delete(admin::sign_out))
        .route("/overview", get(admin::overview))
        .route("/databases", get(admin::databases))
        .route("/people", get(admin::people))
        .route("/activity", get(admin::activity))
        .fallback(async || ApiError::not_found());
    let public = Router::new()
        .route("/write", post(gateway::write))
        .route("/query", post(gateway::query))
        .fallback(async || ApiError::not_found());
    // Any website can show the demo. It has no cookies, so there is nothing to protect.
    let demo = Router::new()
        .route("/", get(demo::show))
        .route("/ask", get(demo::ask))
        .layer(set(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"));
    let website = app.config.web_origin();
    Router::new()
        .nest("/api", console)
        .nest("/api/admin", admin)
        .nest("/v1", public)
        .nest("/demo", demo)
        .route("/auth/github", get(auth::start))
        .route("/auth/github/callback", get(auth::callback))
        .route("/auth/admin", get(admin::start))
        .route("/auth/admin/finish", get(admin::finish))
        .route("/health", get(async || "ok"))
        // Bachs calls this itself, with a signature in place of a cookie.
        .route("/billing/webhook", post(billing::webhook))
        .route("/", get(async move || Redirect::to(&website)))
        .fallback(async || ApiError::not_found())
        .layer(DefaultBodyLimit::max(MOST.request_bytes))
        .layer(set(header::CACHE_CONTROL, "no-store"))
        // Nothing here is a page.
        .layer(set(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; frame-ancestors 'none'",
        ))
        .layer(set(header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(CompressionLayer::new())
        .with_state(app)
}

fn set(name: HeaderName, value: &'static str) -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::overriding(name, HeaderValue::from_static(value))
}

/// Refuses changes that another website asks for with somebody's cookie.
async fn only_from_the_website(
    State(app): State<Arc<App>>,
    request: Request,
    next: Next,
) -> Response {
    let is_change = !matches!(*request.method(), Method::GET | Method::HEAD);
    if is_change && let Err(refused) = app.config.check_origin(request.headers()) {
        return refused.into_response();
    }
    next.run(request).await
}
