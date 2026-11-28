use rocket::{get, routes, Request, Responder, Route};
use rocket::http::Header;
use rocket::request::{FromRequest, Outcome};
use rocket::serde::json::Json;
use mongodb::bson::{doc, Bson, DateTime, Document};
use sha2::{Digest, Sha256};
use crate::services::db_service;
use crate::utils::response::ApiResponse;
use crate::{Result, Error};

// 获取用户信息
#[get("/info?<qq_openid>&<openid>&<id>")]
async fn user_info(
    qq_openid: Option<&str>, 
    openid: Option<&str>, 
    id: Option<&str>,
) -> Result<Json<ApiResponse<serde_json::Value>>> {
    // 获取QQ OpenID
    let qqopenid = qq_openid.or(openid).or(id).ok_or_else(|| {
        Error::BadRequest("id is required".to_string())
    })?;
    
    // 查询数据库
    let user = db_service::find_one(
        "users", 
        doc! { "qq_openid": qqopenid }
    ).await?;
    
    // 检查用户是否存在
    match user {
        Some(user_doc) => {
            Ok(ApiResponse::success(
                serde_json::to_value(user_doc).map_err(|e| {
                    Error::Internal(format!("Failed to serialize user: {}", e))
                })?,
                "User found"
            ))
        }
        None => Err(Error::NotFound("User not found".to_string())),
    }
}

#[derive(Responder)]
struct ExchangeResponse(
    Result<Json<ApiResponse<serde_json::Value>>>,
    Header<'static>,
);

struct EdgeOneRequest<'r>(Option<&'r str>);

#[rocket::async_trait]
impl<'r> FromRequest<'r> for EdgeOneRequest<'r> {
    type Error = std::convert::Infallible;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let single = |name: &'static str| {
            let mut values = request.headers().get(name);
            let value = values.next()?;
            values.next().is_none().then_some(value)
        };
        let id = (|| {
            let id = single("EO-Log-UUID")?;
            if id.is_empty() || id.len() > 20 || !id.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let supplied = single("X-Space-EdgeOne-Origin-Secret")?;
            let secret = std::env::var("QQ_EDGEONE_ORIGIN_SECRET").ok()?;
            if secret.len() != 64 || !secret.bytes().all(|byte| byte.is_ascii_hexdigit())
                || supplied.len() != 64
            {
                return None;
            }
            let difference = Sha256::digest(supplied).iter()
                .zip(Sha256::digest(secret).iter())
                .fold(0u8, |difference, (a, b)| difference | (a ^ b));
            (difference == 0).then_some(id)
        })();
        Outcome::Success(Self(id))
    }
}

#[get("/get?<code>")]
async fn user_get(code: Option<&str>, edgeone: EdgeOneRequest<'_>) -> ExchangeResponse {
    ExchangeResponse(exchange_code(code, edgeone.0).await, Header::new("Cache-Control", "no-store"))
}

const EXCHANGE_MESSAGE: &str = "User information retrieved successfully";

async fn exchange_code(
    code: Option<&str>,
    edgeone_id: Option<&str>,
) -> Result<Json<ApiResponse<serde_json::Value>>> {
    let code = code.ok_or_else(|| Error::BadRequest("Temporary code is required".into()))?;
    let db = db_service::get_db().await?;
    let codes = db.lock().await.collection::<Document>("temp_codes");
    let invalid = || Error::NotFound("Invalid or expired temporary code".into());
    let db_error = |error: mongodb::error::Error| Error::Database(error.to_string());
    let temp = codes.find_one(doc! { "code": code }).await.map_err(db_error)?.ok_or_else(invalid)?;
    if !matches!(temp.get_bool("used"), Ok(false)) {
        return replay_response(&temp, edgeone_id, DateTime::now()).ok_or_else(invalid);
    }
    let expires_at = temp.get_datetime("expires_at").map_err(|_| invalid())?;
    if *expires_at <= DateTime::now() {
        return Err(Error::Gone("Temporary code has expired".into()));
    }
    let openid = temp.get_str("qq_openid")
        .map_err(|_| Error::Internal("Malformed temp code record".into()))?;
    let user = db_service::find_one("users", doc! { "qq_openid": openid }).await?
        .ok_or_else(|| Error::NotFound("User not found".into()))?;
    let user_id = match user.get("_id") {
        Some(Bson::ObjectId(oid)) => oid.to_hex(),
        _ => String::new(),
    };
    let data = serde_json::json!({
        "user_id": user_id,
        "qq_openid": openid,
        "nickname": user.get_str("nickname").unwrap_or(""),
        "avatar": user.get_str("avatar").ok(),
        "gender": user.get_str("gender").ok(),
        "created_at": user.get_str("created_at").unwrap_or(""),
        "updated_at": user.get_str("updated_at").unwrap_or(""),
    });
    let now = DateTime::now();
    if *expires_at <= now {
        return Err(Error::Gone("Temporary code has expired".into()));
    }
    let key = doc! { "_id": temp.get("_id").ok_or_else(invalid)?.clone() };
    let mut filter = key.clone();
    filter.extend(doc! { "used": false, "expires_at": { "$gt": now } });
    let mut consumed = doc! { "used": true };
    if let Some(id) = edgeone_id {
        consumed.extend(doc! { "edgeone_request_id": id, "exchange_response": data.to_string() });
    }
    let update = doc! { "$set": consumed, "$currentDate": { "consumed_at": true } };
    if codes.update_one(filter, update).await.map_err(db_error)?.modified_count == 1 {
        return Ok(ApiResponse::success(data, EXCHANGE_MESSAGE));
    }
    // A concurrent winner may already have stored the response for this exact request.
    let winner = codes.find_one(key).await.map_err(db_error)?.ok_or_else(invalid)?;
    replay_response(&winner, edgeone_id, DateTime::now()).ok_or_else(invalid)
}

fn replay_response(
    temp: &Document,
    edgeone_id: Option<&str>,
    now: DateTime,
) -> Option<Json<ApiResponse<serde_json::Value>>> {
    let id = edgeone_id?;
    let consumed_at = temp.get_datetime("consumed_at").ok()?;
    let age = now.timestamp_millis().checked_sub(consumed_at.timestamp_millis())?;
    if !temp.get_bool("used").ok()?
        || temp.get_str("edgeone_request_id").ok()? != id
        || *temp.get_datetime("expires_at").ok()? <= now
        || !(0..10_000).contains(&age)
    {
        return None;
    }
    let data = serde_json::from_str(temp.get_str("exchange_response").ok()?).ok()?;
    Some(ApiResponse::success(data, EXCHANGE_MESSAGE))
}

pub fn routes() -> Vec<Route> {
    routes![user_info, user_get]
}