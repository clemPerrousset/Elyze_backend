use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use crate::db;

/// Sauvegardes SQLite locales, faites par le serveur lui-même :
/// - au démarrage (donc avant chaque mise à jour appliquée par un redémarrage),
/// - puis toutes les `BACKUP_INTERVAL_SECS`.
///
/// `VACUUM INTO` produit une copie cohérente sans bloquer les écritures (WAL),
/// contrairement à un `cp votes.db` pendant que le serveur tourne.
/// Ces copies restent sur la même machine : les rapatrier ailleurs (voir README).
pub struct BackupConfig {
    pub dir: PathBuf,
    pub keep: usize,
    pub interval_secs: u64,
}

impl BackupConfig {
    /// `BACKUP_DIR=DISABLED` désactive les sauvegardes.
    pub fn from_env() -> Option<Self> {
        let dir = std::env::var("BACKUP_DIR").unwrap_or_else(|_| "backups".to_string());
        if dir == "DISABLED" {
            return None;
        }
        let keep = std::env::var("BACKUP_KEEP")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&k: &usize| k > 0)
            .unwrap_or(30);
        let interval_secs = std::env::var("BACKUP_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(6 * 3600); // 4 sauvegardes / jour → ~7 jours d'historique avec keep = 30
        Some(Self { dir: PathBuf::from(dir), keep, interval_secs })
    }
}

/// Écrit une sauvegarde puis supprime les plus anciennes au-delà de `keep`.
pub async fn run_backup(pool: &SqlitePool, config: &BackupConfig, label: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&config.dir)
        .map_err(|e| format!("création de {} impossible : {e}", config.dir.display()))?;

    let file_name = format!("votes-{}-{label}.db", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
    let path = config.dir.join(file_name);
    let path_str = path.to_str().ok_or("chemin de sauvegarde non UTF-8")?;

    db::backup_into(pool, path_str)
        .await
        .map_err(|e| format!("VACUUM INTO {path_str} : {e}"))?;

    if let Err(e) = rotate(&config.dir, config.keep) {
        tracing::warn!("Rotation des sauvegardes : {}", e);
    }
    Ok(path)
}

/// Les noms commencent par l'horodatage : l'ordre alphabétique est chronologique.
fn rotate(dir: &Path, keep: usize) -> std::io::Result<()> {
    let mut backups: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("votes-") && n.ends_with(".db"))
        })
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(keep);
    for old in &backups[..excess] {
        std::fs::remove_file(old)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_most_recent_and_ignores_other_files() {
        let dir = std::env::temp_dir().join(format!("elyze-backup-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "votes-20270101-000000-auto.db",
            "votes-20270102-000000-auto.db",
            "votes-20270103-000000-startup.db",
            "notes.txt",
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }

        rotate(&dir, 2).unwrap();

        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["notes.txt", "votes-20270102-000000-auto.db", "votes-20270103-000000-startup.db"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
