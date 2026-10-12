use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderValue, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};

use crate::state::AppState;

/// Clé de l'interrupteur manuel dans la table `settings`.
pub const MANUAL_SETTING_KEY: &str = "blackout_manual";

/// Coupure du service pendant les scrutins : la loi interdit de publier des
/// sondages la veille et le jour du vote (loi n° 77-808, art. 11).
///
/// Deux déclencheurs, cumulables :
/// - fenêtres planifiées via `BLACKOUT_WINDOWS` (automatiques, survivent aux redémarrages) ;
/// - interrupteur manuel via `POST /admin/blackout` (persisté en base).
pub struct Blackout {
    windows: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    manual: AtomicBool,
}

#[derive(Debug, PartialEq)]
pub enum BlackoutStatus {
    Inactive,
    /// `until` = fin de la fenêtre planifiée, `None` si coupure manuelle (fin inconnue).
    Active { until: Option<DateTime<Utc>> },
}

impl Blackout {
    pub fn new(windows: Vec<(DateTime<Utc>, DateTime<Utc>)>, manual: bool) -> Self {
        Self { windows, manual: AtomicBool::new(manual) }
    }

    pub fn manual(&self) -> bool {
        self.manual.load(Ordering::SeqCst)
    }

    pub fn set_manual(&self, enabled: bool) {
        self.manual.store(enabled, Ordering::SeqCst);
    }

    pub fn status_at(&self, now: DateTime<Utc>) -> BlackoutStatus {
        if self.manual() {
            return BlackoutStatus::Active { until: None };
        }
        self.windows
            .iter()
            .filter(|(start, end)| *start <= now && now < *end)
            .map(|(_, end)| *end)
            .max()
            .map_or(BlackoutStatus::Inactive, |end| BlackoutStatus::Active { until: Some(end) })
    }
}

/// Format : `début/fin` séparés par des virgules, dates RFC 3339 avec fuseau.
/// Ex : `2027-04-10T00:00:00+02:00/2027-04-11T20:00:00+02:00`
pub fn parse_windows(raw: &str) -> Result<Vec<(DateTime<Utc>, DateTime<Utc>)>, String> {
    raw.split(',')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| {
            let (start, end) = w
                .split_once('/')
                .ok_or_else(|| format!("fenêtre invalide (attendu début/fin) : {w}"))?;
            let parse = |s: &str| {
                DateTime::parse_from_rfc3339(s.trim())
                    .map(|d| d.with_timezone(&Utc))
                    .map_err(|e| format!("date invalide « {s} » : {e}"))
            };
            let (start, end) = (parse(start)?, parse(end)?);
            if end <= start {
                return Err(format!("la fin précède le début : {w}"));
            }
            Ok((start, end))
        })
        .collect()
}

/// Middleware : pendant une coupure, toute route protégée répond 503.
pub async fn guard(State(state): State<Arc<AppState>>, req: Request<Body>, next: Next) -> Response {
    match state.blackout.status_at(Utc::now()) {
        BlackoutStatus::Inactive => next.run(req).await,
        BlackoutStatus::Active { until } => blackout_response(until),
    }
}

fn blackout_response(until: Option<DateTime<Utc>>) -> Response {
    let body = serde_json::json!({
        "error": "election_blackout",
        "message": "Service suspendu pendant le scrutin : la publication de résultats est interdite la veille et le jour du vote.",
        "until": until.map(|u| u.timestamp()),
    });
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
    if let Some(until) = until {
        let secs = (until - Utc::now()).num_seconds().max(0);
        if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn parses_windows_with_timezones() {
        let w = parse_windows(
            " 2027-04-10T00:00:00+02:00/2027-04-11T20:00:00+02:00 , 2027-04-24T00:00:00+02:00/2027-04-25T20:00:00+02:00",
        )
        .unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].0, at("2027-04-09T22:00:00Z"));
        assert_eq!(w[0].1, at("2027-04-11T18:00:00Z"));
    }

    #[test]
    fn empty_config_means_no_window() {
        assert!(parse_windows("").unwrap().is_empty());
        assert!(parse_windows(" , ").unwrap().is_empty());
    }

    #[test]
    fn rejects_malformed_windows() {
        assert!(parse_windows("2027-04-10T00:00:00+02:00").is_err());
        assert!(parse_windows("2027-04-10/2027-04-11").is_err());
        assert!(parse_windows("2027-04-11T20:00:00+02:00/2027-04-10T00:00:00+02:00").is_err());
    }

    #[test]
    fn active_only_inside_window() {
        let b = Blackout::new(parse_windows("2027-04-10T00:00:00+02:00/2027-04-11T20:00:00+02:00").unwrap(), false);
        assert_eq!(b.status_at(at("2027-04-09T21:59:59Z")), BlackoutStatus::Inactive);
        assert_eq!(
            b.status_at(at("2027-04-10T12:00:00Z")),
            BlackoutStatus::Active { until: Some(at("2027-04-11T18:00:00Z")) }
        );
        assert_eq!(b.status_at(at("2027-04-11T18:00:00Z")), BlackoutStatus::Inactive);
    }

    #[test]
    fn manual_switch_overrides_everything() {
        let b = Blackout::new(Vec::new(), false);
        assert_eq!(b.status_at(Utc::now()), BlackoutStatus::Inactive);
        b.set_manual(true);
        assert_eq!(b.status_at(Utc::now()), BlackoutStatus::Active { until: None });
        b.set_manual(false);
        assert_eq!(b.status_at(Utc::now()), BlackoutStatus::Inactive);
    }
}
