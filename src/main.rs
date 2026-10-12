use std::net::SocketAddr;
use std::sync::Arc;

use tokio::sync::Mutex;

mod auth;
mod backup;
mod blackout;
mod db;
mod rate_limit;
mod routes;
mod state;

use state::AppState;

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        )
        .init();

    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite://votes.db".to_string());

    let pool = db::create_pool(&database_url)
        .await
        .expect("Failed to setup database");

    // Sauvegarde AVANT les migrations : chaque mise à jour (= redémarrage)
    // laisse une copie de la base telle qu'elle était avant le nouveau binaire.
    let backup_config = backup::BackupConfig::from_env();
    match &backup_config {
        Some(config) => match backup::run_backup(&pool, config, "startup").await {
            Ok(path) => tracing::info!("Sauvegarde de démarrage : {}", path.display()),
            Err(e) => tracing::error!("Sauvegarde de démarrage impossible : {}", e),
        },
        None => tracing::warn!("Sauvegardes désactivées (BACKUP_DIR=DISABLED)"),
    }

    db::run_migrations(&pool)
        .await
        .expect("Failed to run migrations");

    let votes = db::load_votes(&pool)
        .await
        .expect("Failed to load votes");

    let counts = db::load_counts(&pool)
        .await
        .expect("Failed to load vote counts");

    tracing::info!(
        "Loaded {} votes, {} candidates from DB",
        votes.len(),
        counts.len()
    );

    // Une fenêtre mal écrite doit empêcher le démarrage : mieux vaut un serveur
    // arrêté qu'un serveur qui publie les résultats le jour du vote.
    let windows = blackout::parse_windows(&std::env::var("BLACKOUT_WINDOWS").unwrap_or_default())
        .unwrap_or_else(|e| panic!("BLACKOUT_WINDOWS invalide : {e}"));
    let manual_blackout = db::get_setting(&pool, blackout::MANUAL_SETTING_KEY)
        .await
        .expect("Failed to read blackout setting")
        .as_deref()
        == Some("1");
    for (start, end) in &windows {
        tracing::info!("Coupure planifiée : {} → {}", start, end);
    }
    if manual_blackout {
        tracing::warn!("Coupure manuelle ACTIVE (POST /admin/blackout pour la lever)");
    }

    let state = Arc::new(AppState {
        db: pool.clone(),
        votes: Arc::new(votes),
        counts: Arc::new(counts),
        pending: Arc::new(Mutex::new(Vec::new())),
        flush_lock: Mutex::new(()),
        blackout: blackout::Blackout::new(windows, manual_blackout),
        hmac_secret: std::env::var("VOTE_HMAC_SECRET")
            .expect("VOTE_HMAC_SECRET must be set"),
        admin_token: std::env::var("ADMIN_TOKEN")
            .expect("ADMIN_TOKEN must be set"),
        rate_limits: Arc::new(dashmap::DashMap::new()),
        bans: Arc::new(dashmap::DashMap::new()),
    });

    // Tâche background : flush toutes les 5 secondes
    let flush_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(5));
        loop {
            interval.tick().await;
            flush_pending(&flush_state).await;
        }
    });

    // Tâche background : instantané périodique des compteurs pour le graphique de progression
    let snapshot_state = state.clone();
    let snapshot_interval_secs: u64 = std::env::var("SNAPSHOT_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8 * 3600); // 3 instantanés / jour par défaut
    tokio::spawn(async move {
        if let Err(e) = db::insert_snapshot(&snapshot_state.db, &snapshot_state.counts).await {
            tracing::error!("Initial snapshot error: {}", e);
        }
        let mut interval =
            tokio::time::interval(tokio::time::Duration::from_secs(snapshot_interval_secs));
        interval.tick().await; // le premier tick est immédiat, on l'ignore (snapshot déjà pris ci-dessus)
        loop {
            interval.tick().await;
            if let Err(e) = db::insert_snapshot(&snapshot_state.db, &snapshot_state.counts).await {
                tracing::error!("Snapshot error: {}", e);
            } else {
                tracing::debug!(
                    "Vote snapshot recorded ({} candidates)",
                    snapshot_state.counts.len()
                );
            }
        }
    });

    // Tâche background : sauvegarde périodique (la première a été faite au démarrage)
    if let Some(config) = backup_config {
        let backup_pool = pool.clone();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(tokio::time::Duration::from_secs(config.interval_secs));
            interval.tick().await; // premier tick immédiat : déjà couvert par la sauvegarde de démarrage
            loop {
                interval.tick().await;
                match backup::run_backup(&backup_pool, &config, "auto").await {
                    Ok(path) => tracing::info!("Sauvegarde : {}", path.display()),
                    Err(e) => tracing::error!("Sauvegarde impossible : {}", e),
                }
            }
        });
    }

    let app = routes::create_router(state.clone());

    let addr = std::env::var("LISTEN_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:3000".to_string());

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("Failed to bind");

    tracing::info!("Listening on {}", addr);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .unwrap();

    // Plus aucune requête en cours : on persiste les derniers votes avant de quitter
    // (sinon un `systemctl restart` perdrait jusqu'à 5 s de votes).
    for attempt in 1..=3 {
        if flush_pending(&state).await {
            break;
        }
        tracing::error!("Flush final : échec (tentative {}/3)", attempt);
        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    }
    let remaining = state.pending.lock().await.len();
    if remaining > 0 {
        tracing::error!("Arrêt avec {} opération(s) non persistée(s)", remaining);
    }
    pool.close().await;
    tracing::info!("Arrêt propre terminé");
}

/// Persiste la file d'attente en SQLite. En cas d'erreur, les opérations sont
/// remises en tête de file (avant celles arrivées entre-temps) pour le prochain
/// essai, au lieu d'être perdues. Renvoie `true` si la file est vide ensuite.
async fn flush_pending(state: &AppState) -> bool {
    let _guard = state.flush_lock.lock().await;
    let ops = {
        let mut pending = state.pending.lock().await;
        if pending.is_empty() {
            return true;
        }
        std::mem::take(&mut *pending)
    };
    let count = ops.len();
    match db::flush(&state.db, &ops).await {
        Ok(()) => {
            tracing::debug!("Flushed {} ops to SQLite", count);
            true
        }
        Err(e) => {
            tracing::error!("Flush error ({} ops remises en file) : {}", count, e);
            let mut pending = state.pending.lock().await;
            let newer = std::mem::take(&mut *pending);
            *pending = ops;
            pending.extend(newer);
            false
        }
    }
}

/// SIGTERM (systemctl stop/restart) ou Ctrl+C.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("Failed to listen for Ctrl+C");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to listen for SIGTERM")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("Arrêt demandé : fin des requêtes en cours puis flush final");
}
