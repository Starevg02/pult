//! Отключение и включение учётки через Pult доходит до пользователя и справочника со следующей синхронизацией AD:
//! операция и чтение карточки меняют зеркало раньше неё. На настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, FromRef},
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use pult_core::{Core, Module, Secret, api::CoreModule, crypto::SecretBox, session::CookiePolicy};
use pult_directory::DirectoryModule;
use pult_helpdesk::{HelpdeskState, api::HelpdeskModule};
use pult_people::{PeopleModule, PeopleState};
use pult_testkit::{
    BASE_DN, Directory, FakeDc, FakeUser, SVC_DN, SVC_PASS, TestCa, USER_FILTER, USER_PASS, WRITER_DN, WRITER_PASS,
};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Clone)]
struct St {
    core: Core,
    people: PeopleState,
    helpdesk: HelpdeskState,
}

impl FromRef<St> for Core {
    fn from_ref(s: &St) -> Self {
        s.core.clone()
    }
}
impl FromRef<St> for PeopleState {
    fn from_ref(s: &St) -> Self {
        s.people.clone()
    }
}
impl FromRef<St> for HelpdeskState {
    fn from_ref(s: &St) -> Self {
        s.helpdesk.clone()
    }
}

fn permissions() -> Vec<pult_core::Permission> {
    let mut p = <CoreModule as Module<St>>::permissions(&CoreModule);
    p.extend(<PeopleModule as Module<St>>::permissions(&PeopleModule));
    p.extend(pult_helpdesk::permissions());
    p.extend(pult_directory::permissions());
    p
}

struct Browser {
    app: Router,
    cookies: HashMap<String, String>,
}

impl Browser {
    async fn send(&mut self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method.clone()).uri(uri);
        if !self.cookies.is_empty() {
            let c = self.cookies.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
            req = req.header(header::COOKIE, c);
        }
        if method != Method::GET
            && let Some(t) = self.cookies.get("__Host-pult_csrf")
        {
            req = req.header("x-csrf-token", t.clone());
        }
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let mut req = req.header(header::CONTENT_TYPE, "application/json").body(Body::from(body)).unwrap();
        req.extensions_mut().insert(ConnectInfo("10.0.0.1:5000".parse::<SocketAddr>().unwrap()));
        let resp = self.app.clone().oneshot(req).await.unwrap();
        for v in resp.headers().get_all(header::SET_COOKIE) {
            let s = v.to_str().unwrap();
            let (kv, _) = s.split_once(';').unwrap_or((s, ""));
            let (k, v) = kv.split_once('=').unwrap();
            self.cookies.insert(k.to_string(), v.to_string());
        }
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn get(&mut self, uri: &str) -> (StatusCode, Value) {
        self.send(Method::GET, uri, None).await
    }

    async fn post(&mut self, uri: &str, body: Value) -> (StatusCode, Value) {
        self.send(Method::POST, uri, Some(body)).await
    }

    async fn put(&mut self, uri: &str, body: Value) -> (StatusCode, Value) {
        self.send(Method::PUT, uri, Some(body)).await
    }

    async fn login(app: &Router, login: &str) -> Self {
        let mut b = Self { app: app.clone(), cookies: HashMap::new() };
        let (code, _) = b.post("/api/auth/login", json!({"login": login, "password": USER_PASS})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "вход {login}");
        b
    }
}

/// Выполнить операции каталога из очереди.
async fn pump(core: &Core) {
    let kinds = [pult_directory::JOB.to_string()];
    for j in pult_jobs::claim(&core.db, "test", Some(&kinds), 20, Duration::from_secs(60)).await.unwrap() {
        let op: Uuid = j.payload["operation"].as_str().unwrap().parse().unwrap();
        pult_helpdesk::access::run_operation(core, op, false).await.unwrap();
        pult_jobs::complete(&core.db, &j).await.unwrap();
    }
}

/// Своя пустая база теста.
async fn database(suffix: &str) -> Option<PgPool> {
    let Ok(url) = std::env::var("PULT_TEST_DATABASE_URL") else {
        assert!(std::env::var("CI").is_err(), "в CI нужен PULT_TEST_DATABASE_URL");
        eprintln!("PULT_TEST_DATABASE_URL не задан — интеграционный тест пропущен");
        return None;
    };
    let name = format!("pult_sync{suffix}_{}", std::process::id());
    let mut c = PgConnection::connect(&url).await.expect("подключение");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).execute(&mut c).await.expect("удаление");
    sqlx::query(&format!("CREATE DATABASE {name}")).execute(&mut c).await.expect("создание базы");
    let (base, _) = url.rsplit_once('/').unwrap();
    Some(PgPool::connect(&format!("{base}/{name}")).await.expect("подключение к тестовой базе"))
}

struct Env {
    core: Core,
    app: Router,
    dir: Directory,
    admin: Browser,
    _dc: FakeDc,
}

async fn env(suffix: &str, users: Vec<FakeUser>) -> Option<Env> {
    let pool = database(suffix).await?;
    sqlx::migrate!("../../migrations").run(&pool).await.expect("миграции");
    let core = Core {
        db: pool.clone(),
        secrets: Arc::new(SecretBox::new(&Secret::new("test-key-test-key-test-key-test-key-0"))),
        cookies: CookiePolicy { secure: true },
        permissions: Arc::new(permissions()),
        events: pult_core::events::Hub::default(),
        insecure_mail: false,
        org: Default::default(),
    };
    pult_core::rbac::seed_defaults(&pool, &core.permissions).await.unwrap();
    let dir = Directory::new(users);
    let ca = TestCa::new("Pult Test CA");
    let dc = FakeDc::start(&ca, dir.clone()).await;
    sqlx::query(
        "INSERT INTO ad_domains (dns_name, base_dn, controllers, tls_mode, bind_dn, bind_secret, ca_cert_pem, user_filter, timeout_secs)
         VALUES ('pult.test', $1, $2, 'ldaps', $3, $4, $5, $6, 2)",
    )
    .bind(BASE_DN)
    .bind(vec![dc.endpoint()])
    .bind(SVC_DN)
    .bind(core.secrets.encrypt(&Secret::new(SVC_PASS)).unwrap())
    .bind(ca.pem())
    .bind(USER_FILTER)
    .execute(&pool)
    .await
    .unwrap();
    let st = St {
        core: core.clone(),
        people: PeopleState { ad: Default::default(), initial_superadmin: Some("admin".into()) },
        helpdesk: HelpdeskState { files_dir: std::env::temp_dir().join(format!("pult-sync-{}", std::process::id())) },
    };
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .merge(<CoreModule as Module<St>>::routes(&CoreModule))
        .merge(<PeopleModule as Module<St>>::routes(&PeopleModule))
        .merge(<HelpdeskModule as Module<St>>::routes(&HelpdeskModule))
        .merge(<DirectoryModule as Module<St>>::routes(&DirectoryModule))
        .split_for_parts();
    let app: Router = router.with_state(st);
    let mut admin = Browser::login(&app, "admin").await;
    let body = json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS, "groups": [],
                      "user_ous": [format!("OU=Users,{BASE_DN}")], "attributes": [], "create_ous": [],
                      "archive_ou": "", "require_ticket": false});
    let (code, b) = admin.put("/api/admin/directory", body).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    let mut e = Env { core, app, dir, admin, _dc: dc };
    e.sync("full").await;
    Some(e)
}

/// Пользователь Pult работает; сотрудник в архиве и почему.
type State = (Option<bool>, bool, Option<String>);

impl Env {
    /// Синхронизация: сколько отключено и включено.
    async fn sync(&mut self, kind: &str) -> (i64, i64) {
        let (code, s) = self.admin.post("/api/admin/ad/sync", json!({"kind": kind})).await;
        assert_eq!(code, StatusCode::OK, "{s}");
        (s["disabled"].as_i64().unwrap(), s["enabled"].as_i64().unwrap())
    }

    async fn person(&self, login: &str) -> Uuid {
        sqlx::query_scalar(
            "SELECT p.id FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id WHERE a.sam_account_name = $1",
        )
        .bind(login)
        .fetch_one(&self.core.db)
        .await
        .unwrap()
    }

    async fn operation(&mut self, kind: &str, login: &str) {
        let body = json!({"kind": kind, "person_id": self.person(login).await, "basis": "Проверка", "confirm": true,
                          "idempotency_key": Uuid::now_v7().to_string()});
        let (code, op) = self.admin.post("/api/directory/operations", body).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{op}");
        pump(&self.core).await;
        let (_, op) = self.admin.get(&format!("/api/directory/operations/{}", op["id"].as_str().unwrap())).await;
        assert_eq!(op["status"], "done", "{op}");
    }

    async fn card(&mut self, login: &str) {
        let uri = format!("/api/directory/persons/{}/account", self.person(login).await);
        let (code, b) = self.admin.get(&uri).await;
        assert_eq!(code, StatusCode::OK, "{b}");
    }

    async fn state(&self, login: &str) -> State {
        sqlx::query_as(
            "SELECT u.is_active, p.is_archived, p.archived_reason FROM ad_accounts a
               JOIN persons p ON p.ad_account_id = a.id LEFT JOIN users u ON u.ad_account_id = a.id
              WHERE a.sam_account_name = $1",
        )
        .bind(login)
        .fetch_one(&self.core.db)
        .await
        .unwrap()
    }

    async fn audit(&self, action: &str, login: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM audit_log l JOIN ad_accounts a ON a.id::text = l.object_id
              WHERE l.action = $1 AND a.sam_account_name = $2",
        )
        .bind(action)
        .bind(login)
        .fetch_one(&self.core.db)
        .await
        .unwrap()
    }
}

fn archived() -> State {
    (Some(false), true, Some("ad_disabled".into()))
}

const WORKS: State = (Some(true), false, None);

#[tokio::test]
async fn disabled_in_pult_reaches_the_phonebook() {
    let mut users = vec![FakeUser::person("admin", "Админов", "Адам", 1)];
    for (i, login) in ["ivanov", "petrov", "sidorov", "gone"].into_iter().enumerate() {
        users.push(FakeUser::person(login, &format!("Сотрудник{login}"), "Имя", 10 + u8::try_from(i).unwrap()));
    }
    let Some(mut e) = env("", users).await else { return };
    let mut ivanov = Browser::login(&e.app, "ivanov").await;
    for login in ["petrov", "sidorov"] {
        Browser::login(&e.app, login).await;
    }

    // --- Отключили через Pult: синхронизация убирает в архив и закрывает сеансы один раз ---
    e.operation("user.disable", "ivanov").await;
    assert_eq!(e.state("ivanov").await, WORKS, "до синхронизации");
    assert_eq!(e.sync("incremental").await, (1, 0));
    assert_eq!(e.state("ivanov").await, archived());
    let (code, _) = ivanov.get("/api/me").await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    assert_eq!(e.sync("incremental").await, (0, 0));
    assert_eq!(e.sync("full").await, (0, 0));
    assert_eq!(e.audit("ad.account.disabled", "ivanov").await, 1);

    // --- Включили через Pult: пользователь и сотрудник возвращены ---
    e.operation("user.enable", "ivanov").await;
    assert_eq!(e.sync("incremental").await, (0, 1));
    assert_eq!(e.state("ivanov").await, WORKS);
    assert_eq!(e.sync("full").await, (0, 0));
    assert_eq!(e.audit("ad.account.enabled", "ivanov").await, 1);

    // --- Отключили и включили между синхронизациями: ничего не было ---
    e.operation("user.disable", "ivanov").await;
    e.operation("user.enable", "ivanov").await;
    assert_eq!(e.sync("full").await, (0, 0));

    // --- Отключили в AD, карточку прочитали раньше синхронизации; потом так же включили ---
    e.dir.disable("petrov");
    e.card("petrov").await;
    assert_eq!(e.sync("incremental").await, (1, 0));
    assert_eq!(e.state("petrov").await, archived());
    e.dir.enable("petrov");
    e.card("petrov").await;
    assert_eq!(e.sync("incremental").await, (0, 1));
    assert_eq!(e.state("petrov").await, WORKS);

    // --- Архив по решению человека включение учётки не отменяет ---
    sqlx::query("UPDATE persons SET is_archived = true, archived_at = now(), archived_reason = 'manual' WHERE id = $1")
        .bind(e.person("sidorov").await)
        .execute(&e.core.db)
        .await
        .unwrap();
    e.dir.disable("sidorov");
    assert_eq!(e.sync("full").await, (1, 0));
    e.dir.enable("sidorov");
    assert_eq!(e.sync("full").await, (0, 1));
    assert_eq!(e.state("sidorov").await, (Some(true), true, Some("manual".into())));

    // --- Новая учётка: отключённая с самого начала и включённая — без переходов ---
    for (login, seed) in [("new1", 50), ("new2", 51)] {
        let dn = format!("CN={login},OU=Users,{BASE_DN}");
        let mut u = FakeUser { dn_override: Some(dn), usn: 100_000, ..FakeUser::person(login, login, "Имя", seed) };
        if login == "new2" {
            u = u.disabled();
        }
        let mut all = e.dir.replace_users(Vec::new());
        all.push(u);
        e.dir.replace_users(all);
    }
    assert_eq!(e.sync("full").await, (0, 0));
    assert_eq!(e.sync("full").await, (0, 0));

    // --- Порог массового отключения: сбой выборки по-прежнему останавливает, отключённое через Pult — нет ---
    for login in ["ivanov", "petrov", "sidorov", "new1", "gone"] {
        e.operation("user.disable", login).await;
    }
    let users = e.dir.replace_users(Vec::new());
    let (code, s) = e.admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
    assert_eq!((code, s["error"].as_str()), (StatusCode::BAD_REQUEST, Some("ad_sync_mass_disable")), "{s}");
    assert_eq!(e.state("ivanov").await, WORKS, "ничего не изменено");
    e.dir.replace_users(users);
    assert_eq!(e.sync("full").await, (5, 0));
    assert_eq!(e.state("gone").await, (None, true, Some("ad_disabled".into())));
}

#[tokio::test]
async fn applied_state_migration() {
    const FIX: i64 = 20261213000000;
    let Some(pool) = database("_mig").await else { return };
    let all = sqlx::migrate!("../../migrations");
    let before: Vec<_> = all.iter().filter(|m| m.version < FIX).cloned().collect();
    sqlx::migrate::Migrator { migrations: before.into(), ..sqlx::migrate::Migrator::DEFAULT }
        .run(&pool)
        .await
        .expect("миграции до исправления");
    // Учётка — чем запомнилась порталу: работает; отключена через Pult, а сотрудник не в архиве; отключена давно;
    // пропала; включена через Pult, а сотрудник остался в архиве; включена, а в архив отправил человек.
    sqlx::raw_sql(
        "INSERT INTO ad_domains (id, dns_name, base_dn, controllers, tls_mode, bind_dn, bind_secret)
         VALUES ('00000000-0000-0000-0000-000000000001', 'corp.local', 'DC=corp,DC=local', '{dc.corp.local}', 'ldaps',
                 'CN=svc,DC=corp,DC=local', decode('00', 'hex'));
         WITH d (login, enabled, missing, archived) AS (VALUES
             ('works', true, false, NULL), ('pult_off', false, false, NULL), ('old_off', false, false, 'ad_disabled'),
             ('missing', true, true, 'ad_disabled'), ('pult_on', true, false, 'ad_disabled'), ('manual', true, false, 'manual')),
         a AS (INSERT INTO ad_accounts (domain_id, object_guid, sam_account_name, dn, is_enabled, is_missing)
               SELECT '00000000-0000-0000-0000-000000000001', uuid_v7(), login, 'CN=' || login || ',DC=corp,DC=local', enabled, missing
                 FROM d RETURNING id, sam_account_name)
         INSERT INTO persons (last_name, first_name, source, ad_account_id, is_archived, archived_reason)
         SELECT d.login, 'Имя', 'ad', a.id, d.archived IS NOT NULL, d.archived FROM d JOIN a ON a.sam_account_name = d.login;",
    )
    .execute(&pool)
    .await
    .expect("данные до исправления");
    all.run(&pool).await.expect("миграция на заполненной базе");
    let applied: Vec<String> =
        sqlx::query_scalar("SELECT sam_account_name FROM ad_accounts WHERE applied_active ORDER BY 1")
            .fetch_all(&pool)
            .await
            .unwrap();
    // Отключённых никто в архив не отправит; вернётся только тот, кого отправила туда синхронизация.
    assert_eq!(applied, ["manual", "works"]);
}
