use mongodb::bson::{doc, DateTime, Document};
use rocket::{http::{Header, Status}, local::asynchronous::Client};
use space_api_rs::{config::settings::MongoConfig, routes::user, services::db_service};

// Run against an isolated local MongoDB, e.g. QQ_TEST_MONGO_PORT=27017 cargo test --test qq_exchange -- --ignored.
#[rocket::async_test]
#[ignore = "requires an isolated local MongoDB (QQ_TEST_MONGO_PORT)"]
async fn exchange_replays_only_the_same_trusted_request_for_ten_seconds() {
    let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    std::env::set_var("QQ_EDGEONE_ORIGIN_SECRET", secret);
    let database = format!("space_api_qq_test_{}", mongodb::bson::oid::ObjectId::new());
    let mongo = db_service::initialize_db(&MongoConfig {
        host: "127.0.0.1".into(),
        port: std::env::var("QQ_TEST_MONGO_PORT").unwrap().parse().unwrap(),
        user: None,
        password: None,
        database: database.clone(),
    }).await.unwrap();
    let db = mongo.database(&database);
    let users = db.collection::<Document>("users");
    let codes = db.collection::<Document>("temp_codes");
    users.insert_one(doc! { "qq_openid": "test-user", "nickname": "First" }).await.unwrap();
    let future = DateTime::from_millis(DateTime::now().timestamp_millis() + 60_000);
    for code in ["trusted", "untrusted"] {
        codes.insert_one(doc! { "code": code, "qq_openid": "test-user", "used": false, "expires_at": future }).await.unwrap();
    }
    codes.insert_one(doc! { "code": "expired", "qq_openid": "test-user", "used": false, "expires_at": DateTime::from_millis(0) }).await.unwrap();

    let client = Client::tracked(rocket::build().mount("/user", user::routes())).await.unwrap();
    let trusted = || Header::new("X-Space-EdgeOne-Origin-Secret", secret);
    let uuid = || Header::new("EO-Log-UUID", "5260448351394905550");
    let first = client.get("/user/get?code=trusted").header(trusted()).header(uuid()).dispatch().await;
    assert_eq!(first.status(), Status::Ok);
    let first_body = first.into_string().await.unwrap();
    users.update_one(doc! { "qq_openid": "test-user" }, doc! { "$set": { "nickname": "Changed" } }).await.unwrap();
    let repeat = client.get("/user/get?code=trusted").header(trusted()).header(uuid()).dispatch().await;
    assert_eq!(repeat.status(), Status::Ok);
    assert_eq!(repeat.headers().get_one("Cache-Control"), Some("no-store"));
    assert_eq!(repeat.into_string().await.unwrap(), first_body);
    for attempt in [
        client.get("/user/get?code=trusted").header(uuid()),
        client.get("/user/get?code=trusted").header(trusted()).header(Header::new("EO-Log-UUID", "5260448351394905551")),
        client.get("/user/get?code=trusted").header(trusted()).header(uuid()).header(uuid()),
    ] {
        assert_eq!(attempt.dispatch().await.status(), Status::NotFound);
    }
    let old = DateTime::from_millis(DateTime::now().timestamp_millis() - 10_000);
    codes.update_one(doc! { "code": "trusted" }, doc! { "$set": { "consumed_at": old } }).await.unwrap();
    assert_eq!(client.get("/user/get?code=trusted").header(trusted()).header(uuid()).dispatch().await.status(), Status::NotFound);

    assert_eq!(client.get("/user/get?code=untrusted").header(uuid()).dispatch().await.status(), Status::Ok);
    assert_eq!(client.get("/user/get?code=untrusted").header(trusted()).header(uuid()).dispatch().await.status(), Status::NotFound);
    // TTL cleanup races this assertion, so both expired and already removed are valid.
    assert!(matches!(client.get("/user/get?code=expired").dispatch().await.status(), Status::Gone | Status::NotFound));
    db.drop().await.unwrap();
}
