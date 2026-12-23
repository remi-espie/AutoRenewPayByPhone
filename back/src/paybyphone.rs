use crate::types::{
    Account, Auth, Duration, GetParkingSession, GetQuote, GetRateOptions, ParkingOption,
    ParkingSession, PaymentMethod, PaymentPayload, PostQuote, Quote, Vehicle,
};
use regex::Regex;
use reqwest::{Client, Method, Response};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::json;
use std::error::Error;

#[derive(Debug, Clone)]
pub struct PayByPhone {
    plate: String,
    lot: i32,
    login: String,
    password: String,
    payment_account_id: String,
    api_key: Option<String>,
    auth: Option<Auth>,
    account_id: Option<String>,
    client: Client,
}

struct Header {
    user_agent: &'static str,
    accept_language: &'static str,
    accept_encoding: &'static str,
    referer: &'static str,
    origin: &'static str,
    dnt: &'static str,
    connection: &'static str,
}

const BASE_HEADERS: Header = Header {
    user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/58.0.3029.110 Safari/537.3",
    accept_language: "en-US,en;q=0.5",
    accept_encoding: "gzip, deflate",
    referer: "https://paybyphone.com/",
    origin: "https://paybyphone.com",
    dnt: "1",
    connection: "keep-alive",
};

fn purchase_chunk_minutes(requested_minutes: i16) -> Result<i16, std::io::Error> {
    if requested_minutes <= 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Parking duration must be positive",
        ));
    }

    Ok(requested_minutes.min(15))
}

pub(crate) fn remaining_minutes(requested_minutes: i16, purchased_minutes: i64) -> i16 {
    (i64::from(requested_minutes) - purchased_minutes - 1).clamp(0, i64::from(i16::MAX)) as i16
}

fn extract_main_script(html: &str) -> Result<String, std::io::Error> {
    let pattern =
        Regex::new(r#"<script[^>]*src=[\"']([^\"']*/static/js/main\.[^\"']+\.js)[\"'][^>]*>"#)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    pattern
        .captures(html)
        .and_then(|captures| captures.get(1))
        .map(|capture| capture.as_str().to_string())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Could not find PayByPhone main JavaScript bundle in page",
            )
        })
}

fn extract_api_key(text: &str) -> Result<String, std::io::Error> {
    let pattern = Regex::new(r#"paymentService:\{[^}]*apiKey:"(.*?)""#)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    pattern
        .captures(text)
        .and_then(|captures| captures.get(1))
        .map(|capture| capture.as_str().to_string())
        .filter(|key| !key.is_empty())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Could not find PayByPhone API key in web application bundle",
            )
        })
}

fn first_or_error<'a, T>(items: &'a [T], description: &str) -> Result<&'a T, std::io::Error> {
    items.first().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("PayByPhone returned no {description}"),
        )
    })
}

fn ensure_no_active_session(
    active_plates: &[&str],
    requested_plate: &str,
) -> Result<(), std::io::Error> {
    if active_plates.contains(&requested_plate) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "An active parking session already exists for this plate",
        ));
    }
    Ok(())
}

async fn response_json<T: DeserializeOwned>(
    response: Response,
) -> Result<T, Box<dyn Error + Send + Sync>> {
    let body = response.error_for_status()?.text().await?;
    Ok(serde_json::from_str(&body)?)
}

impl PayByPhone {
    pub fn new(
        plate: String,
        lot: i32,
        login: String,
        password: String,
        payment_account_id: String,
    ) -> Self {
        Self {
            plate,
            lot,
            login,
            password,
            payment_account_id,
            api_key: None,
            auth: None,
            account_id: None,
            client: Client::new(),
        }
    }

    pub async fn init(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        log::info!("Discovering PayByPhone API key...");
        let origin = "https://m2.paybyphone.fr";
        let page = self
            .client
            .get(format!("{origin}/"))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let script_path = extract_main_script(&page)?;
        let script_url =
            if script_path.starts_with("http://") || script_path.starts_with("https://") {
                script_path
            } else {
                format!("{origin}{script_path}")
            };
        let bundle = self
            .client
            .get(script_url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;

        self.api_key = Some(extract_api_key(&bundle)?);
        self.get_user_access_token().await
    }

    async fn get<T: Serialize + ?Sized>(
        &self,
        url: &str,
        params: Option<&T>,
    ) -> Result<Response, Box<dyn Error + Send + Sync>> {
        self.request(Method::GET, url, params).await
    }

    async fn post<T: Serialize + ?Sized>(
        &self,
        url: &str,
        params: Option<&T>,
    ) -> Result<Response, Box<dyn Error + Send + Sync>> {
        self.request(Method::POST, url, params).await
    }

    pub async fn request<T: Serialize + ?Sized>(
        &self,
        method: Method,
        url: &str,
        params: Option<&T>,
    ) -> Result<Response, Box<dyn Error + Send + Sync>> {
        let api_key = self.api_key.as_deref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "PayByPhone is not initialized",
            )
        })?;
        let auth = self.auth.as_ref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "PayByPhone is not authenticated",
            )
        })?;
        let authorization = format!("{} {}", auth.token_type, auth.access_token);
        let mut request = self
            .client
            .request(method.clone(), url)
            .header("User-Agent", BASE_HEADERS.user_agent)
            .header("Accept-Language", BASE_HEADERS.accept_language)
            .header("Accept-Encoding", BASE_HEADERS.accept_encoding)
            .header("Referer", BASE_HEADERS.referer)
            .header("Origin", BASE_HEADERS.origin)
            .header("DNT", BASE_HEADERS.dnt)
            .header("Connection", BASE_HEADERS.connection)
            .header("Accept", "application/json, text/plain, */*")
            .header("x-pbp-version", "2")
            .header("x-api-key", api_key)
            .header("authorization", authorization);

        if let Some(params) = params {
            match method {
                Method::GET => request = request.query(params),
                Method::POST => request = request.json(&json!(params)),
                _ => {}
            }
        }
        log::debug!("Sending PayByPhone request: {} {}", method, url);
        Ok(request.send().await?)
    }

    pub async fn get_vehicles(&self) -> Result<Vec<Vehicle>, Box<dyn Error + Send + Sync>> {
        log::info!("Getting user vehicles...");
        let response = self
            .get::<String>("https://consumer.paybyphoneapis.com/identity/profileservice/v1/members/vehicles/paybyphone", None)
            .await?;
        response_json(response).await
    }

    pub(crate) async fn park(
        &self,
        requested_minutes: i16,
    ) -> Result<Quote, Box<dyn Error + Send + Sync>> {
        log::info!("Parking user...");
        let chunk_minutes = purchase_chunk_minutes(requested_minutes)?;
        let active_sessions = self.get_parking_session().await?;
        let active_plates = active_sessions
            .iter()
            .map(|session| session.vehicle.license_plate.as_str())
            .collect::<Vec<_>>();
        ensure_no_active_session(&active_plates, &self.plate)?;
        let options = self.get_rate_option().await?;
        let rate = &first_or_error(&options, "rate options")?.rate_option_id;
        let quote = self.get_quote(chunk_minutes, rate).await?;
        self.post_quote(quote.clone(), chunk_minutes, rate).await?;
        Ok(quote)
    }

    async fn get_user_access_token(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        log::info!("Getting user access token...");
        let params = [
            ("grant_type", "password"),
            ("username", &self.login),
            ("password", &self.password),
            ("client_id", "paybyphone_webapp"),
        ];
        let response = self
            .client
            .post("https://auth.paybyphoneapis.com/token")
            .header("User-Agent", BASE_HEADERS.user_agent)
            .header("Accept-Language", BASE_HEADERS.accept_language)
            .header("Accept-Encoding", BASE_HEADERS.accept_encoding)
            .header("Referer", BASE_HEADERS.referer)
            .header("Origin", BASE_HEADERS.origin)
            .header("DNT", BASE_HEADERS.dnt)
            .header("Connection", BASE_HEADERS.connection)
            .header("Accept", "application/json, text/plain, */*")
            .header("X-Pbp-ClientType", "WebApp")
            .form(&params)
            .send()
            .await?
            .error_for_status()?;
        self.auth = Some(serde_json::from_str(&response.text().await?)?);

        log::info!("Getting user account ID...");
        let response = self
            .get::<String>("https://consumer.paybyphoneapis.com/parking/accounts", None)
            .await?;
        let accounts: Vec<Account> = response_json(response).await?;
        self.account_id = Some(first_or_error(&accounts, "parking accounts")?.id.clone());
        Ok(())
    }

    async fn get_quote(
        &self,
        duration: i16,
        rate: &str,
    ) -> Result<Quote, Box<dyn Error + Send + Sync>> {
        log::info!("Getting quote...");
        let account_id = self.account_id.as_deref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Missing parking account ID",
            )
        })?;
        let url =
            format!("https://consumer.paybyphoneapis.com/parking/accounts/{account_id}/quote");
        let response = self
            .get(
                &url,
                Some(&GetQuote {
                    location_id: self.lot.to_string(),
                    rate_option_id: rate.to_string(),
                    duration_quantity: duration,
                    duration_time_unit: "Minutes".to_string(),
                    license_plate: self.plate.clone(),
                }),
            )
            .await?;
        response_json(response).await
    }

    async fn post_quote(
        &self,
        quote: Quote,
        duration: i16,
        rate: &str,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        log::info!("Posting parking quote...");
        let account_id = self.account_id.as_deref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Missing parking account ID",
            )
        })?;
        let url =
            format!("https://consumer.paybyphoneapis.com/parking/accounts/{account_id}/sessions/");
        let response = self
            .post(
                &url,
                Some(&PostQuote {
                    license_plate: self.plate.clone(),
                    location_id: self.lot.to_string(),
                    stall: None,
                    rate_option_id: rate.to_string(),
                    start_time: quote.parking_start_time,
                    quote_id: quote.quote_id,
                    duration: Duration {
                        quantity: duration,
                        time_unit: "Minutes".to_string(),
                    },
                    payment_method: PaymentMethod {
                        payment_method_type: "PaymentAccount".to_string(),
                        payload: PaymentPayload {
                            payment_account_id: self.payment_account_id.clone(),
                            cvv: None,
                        },
                    },
                }),
            )
            .await?;
        if response.status().is_success() {
            log::info!("Parking successful");
            Ok(())
        } else {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            Err(std::io::Error::other(format!(
                "PayByPhone rejected parking request ({status}): {body}"
            ))
            .into())
        }
    }

    async fn get_parking_session(
        &self,
    ) -> Result<Vec<ParkingSession>, Box<dyn Error + Send + Sync>> {
        let account_id = self.account_id.as_deref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Missing parking account ID",
            )
        })?;
        let url =
            format!("https://consumer.paybyphoneapis.com/parking/accounts/{account_id}/sessions");
        let response = self
            .get(
                &url,
                Some(&GetParkingSession {
                    period_type: "Current".to_string(),
                }),
            )
            .await?;
        response_json(response).await
    }

    pub(crate) async fn check(&self) -> Result<ParkingSession, Box<dyn Error + Send + Sync>> {
        log::info!("Checking user parking sessions...");
        self.get_parking_session()
            .await?
            .into_iter()
            .find(|session| session.vehicle.license_plate == self.plate)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "No active parking session found",
                )
                .into()
            })
    }

    pub(crate) async fn quote(&self, duration: i16) -> Result<Quote, Box<dyn Error + Send + Sync>> {
        if duration <= 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Parking duration must be positive",
            )
            .into());
        }
        let options = self.get_rate_option().await?;
        let rate = &first_or_error(&options, "rate options")?.rate_option_id;
        self.get_quote(duration, rate).await
    }

    async fn get_rate_option(&self) -> Result<Vec<ParkingOption>, Box<dyn Error + Send + Sync>> {
        log::info!("Getting rate options...");
        let account_id = self.account_id.as_deref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Missing parking account ID",
            )
        })?;
        let url = format!(
            "https://consumer.paybyphoneapis.com/parking/locations/{}/rateOptions",
            self.lot
        );
        let response = self
            .get(
                &url,
                Some(&GetRateOptions {
                    license_plate: self.plate.clone(),
                    parking_account_id: account_id.to_string(),
                }),
            )
            .await?;
        response_json(response).await
    }

    // pub(crate) async fn cancel(&self) {
    //     todo!()
    // }
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_no_active_session, extract_api_key, extract_main_script, first_or_error,
        purchase_chunk_minutes, remaining_minutes,
    };

    #[test]
    fn purchase_chunks_are_positive_and_capped_at_fifteen_minutes() {
        assert_eq!(purchase_chunk_minutes(1).unwrap(), 1);
        assert_eq!(purchase_chunk_minutes(15).unwrap(), 15);
        assert_eq!(purchase_chunk_minutes(16).unwrap(), 15);
        assert_eq!(purchase_chunk_minutes(120).unwrap(), 15);
        assert!(purchase_chunk_minutes(0).is_err());
        assert!(purchase_chunk_minutes(-1).is_err());
    }

    #[test]
    fn remaining_minutes_subtract_the_purchased_chunk_and_one_minute_gap() {
        assert_eq!(remaining_minutes(1, 1), 0);
        assert_eq!(remaining_minutes(15, 15), 0);
        assert_eq!(remaining_minutes(16, 15), 0);
        assert_eq!(remaining_minutes(120, 15), 104);
        assert_eq!(remaining_minutes(104, 15), 88);
        assert_eq!(remaining_minutes(4, 4), 0);
        assert_eq!(remaining_minutes(1, 15), 0);
    }

    #[test]
    fn api_key_is_extracted_from_the_current_bundle_format() {
        assert_eq!(
            extract_api_key(r#"paymentService:{client:"web",apiKey:"test-key"}"#).unwrap(),
            "test-key"
        );
    }

    #[test]
    fn missing_api_key_returns_an_error_instead_of_panicking() {
        assert!(extract_api_key("no payment service key here").is_err());
    }

    #[test]
    fn main_bundle_path_is_discovered_from_html() {
        let html = r#"<script src="/static/js/main.abc123.chunk.js"></script>"#;
        assert_eq!(
            extract_main_script(html).unwrap(),
            "/static/js/main.abc123.chunk.js"
        );
    }

    #[test]
    fn missing_main_bundle_returns_an_error() {
        assert!(extract_main_script("<html></html>").is_err());
    }

    #[test]
    fn missing_rate_options_returns_an_error() {
        assert!(first_or_error::<i32>(&[], "rate options").is_err());
    }

    #[test]
    fn an_existing_active_plate_session_prevents_another_payment() {
        assert!(ensure_no_active_session(&["AA123BB"], "AA123BB").is_err());
        assert!(ensure_no_active_session(&["ZZ999ZZ"], "AA123BB").is_ok());
    }
}
