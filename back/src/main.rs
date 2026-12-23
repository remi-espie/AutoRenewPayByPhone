mod config;
mod middleware;
mod paybyphone;
mod state;
mod types;

use crate::config::{Accounts, Session};
use crate::middleware::auth_middleware;
use axum::extract::{Query, State};
use axum::middleware::from_fn;
use axum::response::IntoResponse;
use axum::{
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use clap::Parser;
use dotenvy::dotenv;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tokio::time::{sleep_until, Instant};

#[derive(Clone, Default)]
struct PaymentLocks(Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>);

impl PaymentLocks {
    async fn for_account(&self, account_name: &str) -> Arc<Mutex<()>> {
        let mut locks = self.0.lock().await;
        locks
            .entry(account_name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

#[derive(Clone)]
struct AppState {
    config: Arc<RwLock<Accounts>>,
    payment_locks: PaymentLocks,
    state_path: Arc<PathBuf>,
}

#[derive(Parser, Debug)]
#[command(version = "0.1.0", author = "Rémi Espié", about, long_about = None)]
struct Args {
    /// The port the application will listen on. Default is 3000.
    #[arg(short, long, default_value = "3000")]
    port: u16,

    /// Bearer token for authentication. Can be set through the BEARER environment variable.
    #[arg(short, long, env)]
    bearer: String,
}

#[derive(Deserialize)]
struct AccountName {
    name: String,
}

#[derive(Deserialize)]
struct Parking {
    name: String,
    duration: i16,
}

#[derive(Serialize)]
struct ParkingResult {
    quote: types::Quote,
    #[serde(rename = "renewalScheduled")]
    renewal_scheduled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

#[tokio::main]
async fn main() {
    env_logger::init();
    dotenv().ok();

    let args = Args::parse();
    let bearer_token = Arc::new(args.bearer.clone());

    log::info!("Reading user config...");
    let state_path = state_file_path();
    let mut accounts = config::read("config.yaml").unwrap_or_else(|e| panic!("{e}"));
    let sessions = state::load(&state_path)
        .await
        .unwrap_or_else(|error| panic!("Failed to load renewal state: {error}"));
    for account in &mut accounts.accounts {
        account.session = sessions.get(&account.name).cloned();
    }
    let config = Arc::new(RwLock::new(accounts));

    let app_state = AppState {
        config: config.clone(),
        payment_locks: PaymentLocks::default(),
        state_path: Arc::new(state_path.clone()),
    };

    let nested = Router::new()
        .route("/healthz", get(()))
        .route("/accounts", get(get_accounts))
        .route("/quote", get(get_quote))
        .route("/park", post(park))
        .route("/check", get(get_sessions))
        .route("/check_renew", get(check_renew))
        .route("/vehicles", get(get_vehicles))
        .with_state(app_state.clone())
        .layer(from_fn(move |req, next| {
            auth_middleware(req, next, bearer_token.clone())
        }));

    let app = Router::new().nest("/api", nested);

    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", args.port))
        .await
        .unwrap();
    log::info!("Listening on 0.0.0.0:{}", args.port);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    log::info!("Starting renewal loop");
    let renewal_state = app_state.clone();
    tokio::spawn(async move {
        let mut next_check = Instant::now();
        loop {
            sleep_until(next_check).await;
            log::debug!("checking renewal at {:?}", chrono::Utc::now());
            next_check += tokio::time::Duration::from_secs(60);
            check_renewal(renewal_state.clone()).await;
        }
    })
    .await
    .unwrap();
}

fn state_file_path() -> PathBuf {
    std::env::var_os("STATE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("state.json"))
}

fn session_snapshot(accounts: &Accounts) -> HashMap<String, Session> {
    accounts
        .accounts
        .iter()
        .filter_map(|account| {
            account
                .session
                .clone()
                .map(|session| (account.name.clone(), session))
        })
        .collect()
}

fn manual_park_allowed(session: Option<&Session>, now: chrono::DateTime<chrono::Utc>) -> bool {
    session.is_none_or(|session| session.paused || session.next_check <= now)
}

async fn initalize_pay_by_phone(
    config: Arc<RwLock<Accounts>>,
    account_name: String,
) -> Result<paybyphone::PayByPhone, Box<dyn Error + Send + Sync>> {
    let account = {
        let accounts = config.read().await;
        accounts
            .accounts
            .iter()
            .find(|account| account.name == account_name)
            .map(|account| {
                (
                    account.plate.clone(),
                    account.lot,
                    account.pay_by_phone.login.clone(),
                    account.pay_by_phone.password.clone(),
                    account.pay_by_phone.payment_account_id.clone(),
                )
            })
    };
    let Some((plate, lot, login, password, payment_account_id)) = account else {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "Account not found").into());
    };

    let mut pay_by_phone =
        paybyphone::PayByPhone::new(plate, lot, login, password, payment_account_id);
    pay_by_phone.init().await.map_err(|error| {
        log::error!("PayByPhone initialization failed: {error}");
        std::io::Error::other(format!("Failed to initialize PayByPhone: {error}"))
    })?;
    log::info!("PayByPhone initialized");
    Ok(pay_by_phone)
}

async fn get_sessions(
    State(state): State<AppState>,
    Query(account_name): Query<AccountName>,
) -> impl IntoResponse {
    match initalize_pay_by_phone(state.config.clone(), account_name.name).await {
        Ok(pay_by_phone) => {
            log::info!("Checking...");
            match pay_by_phone.check().await {
                Ok(sessions) => (StatusCode::OK, Json(sessions)).into_response(),
                Err(e) => {
                    log::error!("{:?}", e);
                    (StatusCode::INTERNAL_SERVER_ERROR, Json(e.to_string())).into_response()
                }
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(format!("Failed to initialize PayByPhone: {}", e)),
        )
            .into_response(),
    }
}

async fn check_renew(
    State(state): State<AppState>,
    Query(account_name): Query<AccountName>,
) -> impl IntoResponse {
    match state
        .config
        .read()
        .await
        .accounts
        .iter()
        .find(|a| a.name == account_name.name)
    {
        Some(conf) => match conf.clone().session {
            Some(session) => (StatusCode::OK, Json(session)).into_response(),
            None => (StatusCode::NOT_FOUND, Json("No session found")).into_response(),
        },
        None => (StatusCode::BAD_REQUEST, Json("No session found")).into_response(),
    }
}

async fn get_vehicles(
    State(state): State<AppState>,
    Query(account_name): Query<AccountName>,
) -> impl IntoResponse {
    match initalize_pay_by_phone(state.config.clone(), account_name.name).await {
        Ok(pay_by_phone) => {
            log::info!("Getting vehicles...");
            match pay_by_phone.get_vehicles().await {
                Ok(vehicles) => (StatusCode::OK, Json(vehicles)).into_response(),
                Err(e) => {
                    log::error!("{:?}", e);
                    (StatusCode::INTERNAL_SERVER_ERROR, Json(e.to_string())).into_response()
                }
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(format!("Failed to initialize PayByPhone: {}", e)),
        )
            .into_response(),
    }
}

async fn get_quote(
    State(state): State<AppState>,
    Query(parking): Query<Parking>,
) -> impl IntoResponse {
    if parking.duration <= 0 {
        return (StatusCode::BAD_REQUEST, Json("Duration must be positive")).into_response();
    }
    match initalize_pay_by_phone(state.config.clone(), parking.name).await {
        Ok(pay_by_phone) => {
            log::info!("Getting quote...");
            match pay_by_phone.quote(parking.duration).await {
                Ok(quote) => (StatusCode::OK, Json(quote)).into_response(),
                Err(e) => {
                    log::error!("{:?}", e);
                    (StatusCode::INTERNAL_SERVER_ERROR, Json(e.to_string())).into_response()
                }
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(format!("Failed to initialize PayByPhone: {}", e)),
        )
            .into_response(),
    }
}

async fn park(State(state): State<AppState>, Json(parking): Json<Parking>) -> impl IntoResponse {
    if parking.duration <= 0 {
        return (StatusCode::BAD_REQUEST, Json("Duration must be positive")).into_response();
    }

    let payment_lock = state.payment_locks.for_account(&parking.name).await;
    let _payment_guard = payment_lock.lock_owned().await;

    // Persist the in-flight marker before any PayByPhone calls. If the result is
    // ambiguous or state persistence later fails, startup will not replay it.
    {
        let mut accounts = state.config.write().await;
        let Some(account) = accounts
            .accounts
            .iter_mut()
            .find(|account| account.name == parking.name)
        else {
            return (StatusCode::NOT_FOUND, Json("Account not found")).into_response();
        };
        if !manual_park_allowed(account.session.as_ref(), chrono::Utc::now()) {
            return (
                StatusCode::CONFLICT,
                Json("An active or scheduled parking session already exists"),
            )
                .into_response();
        }
        account.session = Some(Session {
            next_check: chrono::Utc::now(),
            duration: parking.duration,
            paused: false,
            in_flight: true,
        });
        if let Err(error) = state::save(&state.state_path, &session_snapshot(&accounts)).await {
            if let Some(session) = accounts
                .accounts
                .iter_mut()
                .find(|account| account.name == parking.name)
                .and_then(|account| account.session.as_mut())
            {
                session.in_flight = false;
                session.paused = true;
            }
            log::error!("Payment was not sent because attempt state could not be saved: {error}");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json("Payment was not sent because renewal state could not be saved"),
            )
                .into_response();
        }
    }

    let result = match initalize_pay_by_phone(state.config.clone(), parking.name.clone()).await {
        Ok(pay_by_phone) => pay_by_phone.park(parking.duration).await,
        Err(error) => Err(error),
    };

    match result {
        Ok(quote) => {
            let purchased_minutes =
                (quote.parking_expiry_time - quote.parking_start_time).num_minutes();
            let duration = paybyphone::remaining_minutes(parking.duration, purchased_minutes);
            let next_check = quote.parking_expiry_time + chrono::Duration::minutes(1);
            let mut accounts = state.config.write().await;
            let mut renewal_scheduled = false;
            if let Some(account) = accounts
                .accounts
                .iter_mut()
                .find(|account| account.name == parking.name)
            {
                account.session = Some(Session {
                    next_check,
                    duration,
                    paused: false,
                    in_flight: false,
                });
                match state::save(&state.state_path, &session_snapshot(&accounts)).await {
                    Ok(()) => renewal_scheduled = true,
                    Err(error) => {
                        if let Some(session) = accounts
                            .accounts
                            .iter_mut()
                            .find(|account| account.name == parking.name)
                            .and_then(|account| account.session.as_mut())
                        {
                            session.paused = true;
                        }
                        log::error!(
                            "Parking succeeded, but renewal state could not be persisted: {error}"
                        );
                    }
                }
            }
            drop(accounts);
            let warning = (!renewal_scheduled).then(|| {
                "Parking succeeded, but automatic renewal was not saved. Check the PayByPhone session before restarting.".to_string()
            });
            (
                StatusCode::ACCEPTED,
                Json(ParkingResult {
                    quote,
                    renewal_scheduled,
                    warning,
                }),
            )
                .into_response()
        }
        Err(error) => {
            log::error!("Parking attempt failed: {error}");
            let mut accounts = state.config.write().await;
            if let Some(session) = accounts
                .accounts
                .iter_mut()
                .find(|account| account.name == parking.name)
                .and_then(|account| account.session.as_mut())
            {
                session.in_flight = false;
                session.paused = true;
            }
            if let Err(save_error) =
                state::save(&state.state_path, &session_snapshot(&accounts)).await
            {
                log::error!("Could not persist paused parking state: {save_error}");
            }
            (
                StatusCode::BAD_GATEWAY,
                Json("Could not confirm the parking outcome. Check PayByPhone before retrying."),
            )
                .into_response()
        }
    }
}

async fn get_accounts(State(state): State<AppState>) -> impl IntoResponse {
    (StatusCode::OK, Json(state.config.read().await.clone())).into_response()
}

async fn check_renewal(state: AppState) {
    let now = chrono::Utc::now();
    let due_accounts = {
        let accounts = state.config.read().await;
        accounts
            .accounts
            .iter()
            .filter_map(|account| {
                account.session.as_ref().and_then(|session| {
                    state::should_renew(session, now)
                        .then(|| (account.name.clone(), session.duration, session.next_check))
                })
            })
            .collect::<Vec<_>>()
    };

    for (account_name, remaining_duration, expected_check) in due_accounts {
        let payment_lock = state.payment_locks.for_account(&account_name).await;
        let _payment_guard = payment_lock.lock_owned().await;
        log::info!("Renewing account {account_name}");

        // Persist an in-flight marker before sending a non-idempotent payment request.
        // If the process exits after PayByPhone accepts the request, restart must not replay it.
        let can_attempt = {
            let mut accounts = state.config.write().await;
            {
                let Some(account) = accounts
                    .accounts
                    .iter_mut()
                    .find(|account| account.name == account_name)
                else {
                    continue;
                };
                let Some(session) = account.session.as_mut() else {
                    continue;
                };
                if session.paused || session.in_flight || session.next_check != expected_check {
                    continue;
                }
                session.in_flight = true;
            }
            match state::save(&state.state_path, &session_snapshot(&accounts)).await {
                Ok(()) => true,
                Err(error) => {
                    if let Some(session) = accounts
                        .accounts
                        .iter_mut()
                        .find(|account| account.name == account_name)
                        .and_then(|account| account.session.as_mut())
                    {
                        session.in_flight = false;
                        session.paused = true;
                    }
                    log::error!("Cannot persist renewal attempt; payment was not sent: {error}");
                    false
                }
            }
        };
        if !can_attempt {
            continue;
        }

        let result = match initalize_pay_by_phone(state.config.clone(), account_name.clone()).await
        {
            Ok(pay_by_phone) => pay_by_phone.park(remaining_duration).await,
            Err(error) => Err(error),
        };

        let mut accounts = state.config.write().await;
        let Some(account) = accounts
            .accounts
            .iter_mut()
            .find(|account| account.name == account_name)
        else {
            continue;
        };
        let Some(session) = account.session.as_mut() else {
            continue;
        };
        if session.next_check != expected_check || !session.in_flight {
            continue;
        }

        match result {
            Ok(quote) => {
                let purchased_minutes =
                    (quote.parking_expiry_time - quote.parking_start_time).num_minutes();
                session.duration =
                    paybyphone::remaining_minutes(remaining_duration, purchased_minutes);
                session.next_check = quote.parking_expiry_time + chrono::Duration::minutes(1);
                session.paused = false;
                session.in_flight = false;
                log::info!("Vehicle parked");
            }
            Err(error) => {
                session.paused = true;
                session.in_flight = false;
                log::error!("Renewal for {account_name} failed and is paused: {error}");
            }
        }

        if let Err(error) = state::save(&state.state_path, &session_snapshot(&accounts)).await {
            log::error!("Could not persist renewal state for {account_name}: {error}");
        }
    }
}

#[cfg(test)]
mod payment_lock_tests {
    use super::{manual_park_allowed, PaymentLocks};
    use crate::config::Session;
    use chrono::Utc;

    #[tokio::test]
    async fn payment_locks_serialize_by_account_name() {
        let locks = PaymentLocks::default();
        let first = locks.for_account("car-a").await;
        let second = locks.for_account("car-a").await;
        let other = locks.for_account("car-b").await;

        let first_guard = first.try_lock().unwrap();
        assert!(second.try_lock().is_err());
        assert!(other.try_lock().is_ok());
        drop(first_guard);
        assert!(second.try_lock().is_ok());
    }

    #[test]
    fn manual_parking_is_rejected_while_a_known_session_is_scheduled() {
        let now = Utc::now();
        let session = Session {
            next_check: now + chrono::Duration::minutes(1),
            duration: 30,
            paused: false,
            in_flight: false,
        };
        assert!(!manual_park_allowed(Some(&session), now));
        assert!(manual_park_allowed(None, now));
    }
}
