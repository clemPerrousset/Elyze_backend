use dashmap::DashMap;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;
use std::str::FromStr;

use crate::state::PendingOp;

pub async fn create_pool(database_url: &str) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true);

    SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
}

pub async fn run_migrations(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS candidates (
            id TEXT PRIMARY KEY,
            created_at INTEGER NOT NULL DEFAULT (unixepoch())
        )",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS votes (
            phone_id     TEXT PRIMARY KEY,
            candidate_id TEXT NOT NULL,
            voted_at     INTEGER NOT NULL DEFAULT (unixepoch()),
            FOREIGN KEY (candidate_id) REFERENCES candidates(id) ON DELETE CASCADE
        )",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_votes_candidate ON votes(candidate_id)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS vote_snapshots (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            candidate_id TEXT NOT NULL,
            vote_count   INTEGER NOT NULL,
            captured_at  INTEGER NOT NULL DEFAULT (unixepoch())
        )",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_snapshots_candidate_date ON vote_snapshots(candidate_id, captured_at)",
    )
    .execute(pool)
    .await?;

    // Réglages persistants (ex : interrupteur manuel de coupure électorale).
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS settings (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;

    // ⚠️ Migrations additives uniquement (CREATE ... IF NOT EXISTS, ADD COLUMN) :
    // jamais de DROP / recréation de table, la base de prod n'est pas jetable.
    Ok(())
}

pub async fn get_setting(pool: &SqlitePool, key: &str) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(String,)> = sqlx::query_as("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(v,)| v))
}

pub async fn set_setting(pool: &SqlitePool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

/// Copie cohérente de toute la base vers `path` (fichier inexistant), sans bloquer les écritures.
pub async fn backup_into(pool: &SqlitePool, path: &str) -> Result<(), sqlx::Error> {
    sqlx::query("VACUUM INTO ?").bind(path).execute(pool).await?;
    Ok(())
}

/// Charge tous les votes depuis SQLite au démarrage.
pub async fn load_votes(pool: &SqlitePool) -> Result<DashMap<String, String>, sqlx::Error> {
    let map = DashMap::new();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT phone_id, candidate_id FROM votes")
            .fetch_all(pool)
            .await?;
    for (phone_id, candidate_id) in rows {
        map.insert(phone_id, candidate_id);
    }
    Ok(map)
}

/// Charge les compteurs depuis SQLite au démarrage.
pub async fn load_counts(pool: &SqlitePool) -> Result<DashMap<String, i64>, sqlx::Error> {
    let map = DashMap::new();

    let candidates: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM candidates")
            .fetch_all(pool)
            .await?;
    for (id,) in candidates {
        map.insert(id, 0i64);
    }

    let counts: Vec<(String, i64)> =
        sqlx::query_as("SELECT candidate_id, COUNT(*) FROM votes GROUP BY candidate_id")
            .fetch_all(pool)
            .await?;
    for (id, cnt) in counts {
        map.insert(id, cnt);
    }

    Ok(map)
}

/// Flush un batch d'opérations en SQLite dans une seule transaction.
/// Emprunte les ops : en cas d'erreur, l'appelant peut les remettre en file.
pub async fn flush(pool: &SqlitePool, ops: &[PendingOp]) -> Result<(), sqlx::Error> {
    if ops.is_empty() {
        return Ok(());
    }

    let mut tx = pool.begin().await?;

    for op in ops {
        match op {
            PendingOp::Upsert(phone_id, candidate_id) => {
                sqlx::query(
                    "INSERT INTO candidates (id) VALUES (?) ON CONFLICT DO NOTHING",
                )
                .bind(&candidate_id)
                .execute(&mut *tx)
                .await?;

                sqlx::query(
                    "INSERT INTO votes (phone_id, candidate_id) VALUES (?, ?)
                     ON CONFLICT(phone_id) DO UPDATE SET candidate_id = excluded.candidate_id, voted_at = unixepoch()",
                )
                .bind(&phone_id)
                .bind(&candidate_id)
                .execute(&mut *tx)
                .await?;
            }
            PendingOp::Delete(phone_id) => {
                sqlx::query("DELETE FROM votes WHERE phone_id = ?")
                    .bind(&phone_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }

    tx.commit().await?;
    Ok(())
}

/// Fusionne `from` dans `to` : tous les votes de `from` passent à `to`, puis la ligne
/// `from` est supprimée (plus aucun vote dessus : la cascade n'efface rien).
/// Une seule transaction : tout ou rien. Renvoie le nombre de votes déplacés.
/// Les anciens instantanés (`vote_snapshots`) ne sont volontairement pas réécrits.
pub async fn merge_candidate(pool: &SqlitePool, from: &str, to: &str) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;

    let moved = sqlx::query("UPDATE votes SET candidate_id = ? WHERE candidate_id = ?")
        .bind(to)
        .bind(from)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    sqlx::query("DELETE FROM candidates WHERE id = ?")
        .bind(from)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(moved)
}

/// Enregistre un instantané des compteurs actuels (un point par candidat, même timestamp).
pub async fn insert_snapshot(
    pool: &SqlitePool,
    counts: &DashMap<String, i64>,
) -> Result<(), sqlx::Error> {
    if counts.is_empty() {
        return Ok(());
    }

    let captured_at = chrono::Utc::now().timestamp();
    let mut tx = pool.begin().await?;

    for entry in counts.iter() {
        sqlx::query(
            "INSERT INTO vote_snapshots (candidate_id, vote_count, captured_at) VALUES (?, ?, ?)",
        )
        .bind(entry.key())
        .bind(*entry.value())
        .bind(captured_at)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Historique des voix dans le temps pour les candidats demandés (tous si `candidate_ids` est vide).
pub async fn get_history(
    pool: &SqlitePool,
    candidate_ids: &[String],
) -> Result<Vec<(String, i64, i64)>, sqlx::Error> {
    if candidate_ids.is_empty() {
        sqlx::query_as(
            "SELECT candidate_id, vote_count, captured_at FROM vote_snapshots ORDER BY captured_at ASC",
        )
        .fetch_all(pool)
        .await
    } else {
        let placeholders = candidate_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT candidate_id, vote_count, captured_at FROM vote_snapshots WHERE candidate_id IN ({}) ORDER BY captured_at ASC",
            placeholders
        );
        let mut query = sqlx::query_as(&sql);
        for id in candidate_ids {
            query = query.bind(id);
        }
        query.fetch_all(pool).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn temp_pool() -> (SqlitePool, std::path::PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("elyze-test-{}-{nanos}.db", std::process::id()));
        let pool = create_pool(&format!("sqlite://{}", path.display())).await.unwrap();
        run_migrations(&pool).await.unwrap();
        (pool, path)
    }

    #[tokio::test]
    async fn merge_moves_votes_and_drops_source_candidate() {
        let (pool, path) = temp_pool().await;
        for id in ["a", "b", "c"] {
            sqlx::query("INSERT INTO candidates (id) VALUES (?)").bind(id).execute(&pool).await.unwrap();
        }
        for (phone, cand) in [("p1", "a"), ("p2", "a"), ("p3", "b"), ("p4", "c")] {
            sqlx::query("INSERT INTO votes (phone_id, candidate_id) VALUES (?, ?)")
                .bind(phone)
                .bind(cand)
                .execute(&pool)
                .await
                .unwrap();
        }

        assert_eq!(merge_candidate(&pool, "a", "c").await.unwrap(), 2);

        let counts = load_counts(&pool).await.unwrap();
        assert!(counts.get("a").is_none(), "le candidat fusionné doit disparaître");
        assert_eq!(*counts.get("c").unwrap(), 3);
        assert_eq!(*counts.get("b").unwrap(), 1);
        assert_eq!(load_votes(&pool).await.unwrap().len(), 4, "aucun vote perdu");

        pool.close().await;
        let _ = std::fs::remove_file(&path);
    }
}
