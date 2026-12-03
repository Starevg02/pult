//! Кадровые события, этап Р5 (ADR-0008), на настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Каждый тест создаёт отдельную базу.
//!
//! Источник выключен по умолчанию; ключ — только подавать события; одно событие — одна заявка (повтор, гонка);
//! сотрудник — только по табельному номеру; без согласования ничего не меняется; перенос и отмена до и после начала;
//! особые учётки — вручную; массовые события ждут администратора; CSV с предпросмотром.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, FromRef},
    http::{Method, Request, StatusCode, header},
};
use base64::Engine;
use http_body_util::BodyExt;
use pult_core::{Core, Module, Secret, api::CoreModule, crypto::SecretBox, session::CookiePolicy};
use pult_directory::DirectoryModule;
use pult_helpdesk::{HelpdeskState, api::HelpdeskModule, hr};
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

    /// Запуск сценария заявки.
    async fn run(&mut self, n: i64) -> Value {
        let (code, r) = self.get(&format!("/api/helpdesk/tickets/{n}/scenarios")).await;
        assert_eq!(code, StatusCode::OK, "{r}");
        r.as_array().unwrap().first().cloned().unwrap_or_else(|| panic!("в заявке {n} нет запуска"))
    }

    async fn decide(&mut self, step: &Value) {
        let id = step["id"].as_str().unwrap();
        let (code, b) = self.post(&format!("/api/helpdesk/scenario-steps/{id}/decide"), json!({"approve": true})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
}

/// Очередь задач — так же, как её разбирает сервер (разбор кадровых событий тест запускает сам).
async fn pump(core: &Core) {
    let kinds: Vec<String> = [
        pult_helpdesk::scenario::JOB,
        pult_helpdesk::scenario::STEP_JOB,
        pult_directory::JOB,
        pult_helpdesk::robot::JOB,
    ]
    .map(String::from)
    .into();
    for _ in 0..200 {
        let jobs = pult_jobs::claim(&core.db, "test", Some(&kinds), 20, Duration::from_secs(60)).await.unwrap();
        if jobs.is_empty() {
            return;
        }
        for j in jobs {
            match j.kind.as_str() {
                pult_helpdesk::scenario::JOB => {
                    pult_helpdesk::scenario::tick(core).await.unwrap();
                }
                pult_helpdesk::scenario::STEP_JOB => {
                    pult_helpdesk::scenario::run_job(core, &j.payload, j.attempt >= j.max_attempts).await.unwrap()
                }
                pult_helpdesk::robot::JOB => {
                    pult_helpdesk::robot::tick(core).await.unwrap();
                }
                _ => {
                    let op: Uuid = j.payload["operation"].as_str().unwrap().parse().unwrap();
                    pult_helpdesk::access::run_operation(core, op, false).await.unwrap();
                }
            }
            pult_jobs::complete(&core.db, &j).await.unwrap();
        }
    }
    panic!("очередь не опустела");
}

/// Фамилия сотрудника `empN`.
fn surname(i: u8) -> String {
    format!("Сотрудников{}", ["А", "Б", "В", "Г", "Д", "Е", "Ж", "З", "И"][usize::from(i) - 1])
}

/// Стенд: домен, портал, вход администратора.
struct Env {
    core: Core,
    app: Router,
    dir: Directory,
    admin: Browser,
    _dc: FakeDc,
}

const FIRED: &str = "OU=Fired";
const AD: [&str; 6] = [
    "directory.group.add_member",
    "directory.group.remove_member",
    "directory.user.create",
    "directory.user.edit",
    "directory.user.flags",
    "directory.user.offboard",
];

async fn env(test: &str) -> Option<Env> {
    let Ok(url) = std::env::var("PULT_TEST_DATABASE_URL") else {
        assert!(std::env::var("CI").is_err(), "в CI нужен PULT_TEST_DATABASE_URL");
        eprintln!("PULT_TEST_DATABASE_URL не задан — интеграционный тест пропущен");
        return None;
    };
    let name = format!("pult_hr_{test}_{}", std::process::id());
    let mut c = PgConnection::connect(&url).await.expect("подключение");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).execute(&mut c).await.expect("удаление");
    sqlx::query(&format!("CREATE DATABASE {name}")).execute(&mut c).await.expect("создание базы");
    let (base, _) = url.rsplit_once('/').unwrap();
    let pool = PgPool::connect(&format!("{base}/{name}")).await.expect("подключение к тестовой базе");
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
    let mut users = vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("eng2", "Инженеров", "Второй", 3),
        FakeUser::person("boss", "Начальников", "Борис", 4),
        FakeUser::person("vip", "Директоров", "Виктор", 5).protected(),
        FakeUser::person("svc-pult-writer", "Служебный", "Писатель", 6),
    ];
    for i in 1..=9 {
        users.push(FakeUser::person(&format!("emp{i}"), &surname(i), "Иван", 20 + i));
    }
    let dir = Directory::new(users);
    dir.add_ou(&format!("OU=New,{BASE_DN}"));
    dir.add_ou(&format!("{FIRED},{BASE_DN}"));
    dir.add_group("Склад", &[]);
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
        helpdesk: HelpdeskState { files_dir: std::env::temp_dir().join(format!("pult-hr-{}", std::process::id())) },
    };
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .merge(<CoreModule as Module<St>>::routes(&CoreModule))
        .merge(<PeopleModule as Module<St>>::routes(&PeopleModule))
        .merge(<HelpdeskModule as Module<St>>::routes(&HelpdeskModule))
        .merge(<DirectoryModule as Module<St>>::routes(&DirectoryModule))
        .split_for_parts();
    let app: Router = router.with_state(st);
    let mut admin = Browser::login(&app, "admin").await;
    let (code, s) = admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
    assert_eq!(code, StatusCode::OK, "{s}");
    // Запись в AD: области, права робота, профиль подразделения.
    sqlx::query(
        "INSERT INTO role_permissions (role_id, permission) SELECT r.id, p FROM roles r, unnest($1::text[]) p
          WHERE r.code IN ('robot', 'engineer') ON CONFLICT DO NOTHING",
    )
    .bind(AD.to_vec())
    .execute(&pool)
    .await
    .unwrap();
    let new_ou = format!("OU=New,{BASE_DN}");
    let group = Directory::group_dn("Склад");
    let body = json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS, "groups": [group],
                      "user_ous": [format!("OU=Users,{BASE_DN}"), new_ou],
                      "attributes": ["title", "department", "physicalDeliveryOfficeName", "manager"],
                      "create_ous": [new_ou], "create_requires_approval": false, "require_ticket": true,
                      "archive_ou": format!("{FIRED},{BASE_DN}")});
    let (code, b) = admin.put("/api/admin/directory", body).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    let dept: Uuid = sqlx::query_scalar("INSERT INTO departments (name) VALUES ('Отдел склада') RETURNING id")
        .fetch_one(&pool)
        .await
        .unwrap();
    let body =
        json!({"name": "Склад", "ou": new_ou, "groups": [group], "upn_suffix": "pult.test", "department_id": dept});
    let (code, b) = admin.post("/api/admin/directory/profiles", body).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    Some(Env { core, app, dir, admin, _dc: dc })
}

impl Env {
    async fn person(&self, login: &str) -> Uuid {
        sqlx::query_scalar(
            "SELECT p.id FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id WHERE a.sam_account_name = $1",
        )
        .bind(login)
        .fetch_one(&self.core.db)
        .await
        .unwrap()
    }

    async fn engineer(&mut self, login: &str) -> Browser {
        let b = Browser::login(&self.app, login).await;
        let id: Uuid = sqlx::query_scalar(
            "SELECT u.id FROM users u JOIN ad_accounts a ON a.id = u.ad_account_id WHERE a.sam_account_name = $1",
        )
        .bind(login)
        .fetch_one(&self.core.db)
        .await
        .unwrap();
        let (code, r) = self.admin.put(&format!("/api/admin/users/{id}/roles"), json!({"roles": ["engineer"]})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{r}");
        b
    }

    /// Сценарий поставки: сохранить и включить или выключить.
    async fn shipped(&mut self, code: &str, active: bool) {
        let (_, list) = self.admin.get("/api/admin/helpdesk/scenarios").await;
        let s = list.as_array().unwrap().iter().find(|s| s["code"] == code).unwrap().clone();
        let uri = format!("/api/admin/helpdesk/scenarios/{}", s["id"].as_str().unwrap());
        let body = json!({"name": s["name"], "description": s["description"], "category_id": s["category_id"],
                          "is_active": active, "steps": s["steps"]});
        let (status, b) = self.admin.put(&uri, body).await;
        assert_eq!(status, StatusCode::OK, "{b}");
    }

    async fn settings(&mut self, enabled: bool, max: i64) {
        let body = json!({"enabled": enabled, "max_per_day": max, "retention_days": 365});
        let (code, b) = self.admin.put("/api/admin/helpdesk/hr", body).await;
        assert_eq!(code, StatusCode::OK, "{b}");
    }

    /// Связь табельного номера, которую раньше сделал человек.
    async fn link(&self, number: &str, login: &str) {
        sqlx::query("INSERT INTO hr_employees (employee_id, person_id) VALUES ($1, $2)")
            .bind(number)
            .bind(self.person(login).await)
            .execute(&self.core.db)
            .await
            .unwrap();
    }

    /// Запрос с ключом (или без него).
    async fn api(&self, method: Method, uri: &str, key: &str, body: &Value) -> (StatusCode, Value) {
        call(self.app.clone(), method, uri, key, body.to_string()).await
    }

    /// Подать одно событие: итог.
    async fn submit(&self, key: &str, event: Value) -> String {
        let (code, r) = self.api(Method::POST, EVENTS, key, &json!({"events": [event]})).await;
        assert_eq!(code, StatusCode::OK, "{r}");
        r["results"][0]["result"].as_str().unwrap().to_string()
    }

    async fn tick(&self) {
        hr::tick(&self.core).await.unwrap();
        pump(&self.core).await;
    }

    async fn event(&mut self, event_id: &str) -> Value {
        let (code, r) = self.admin.get("/api/admin/helpdesk/hr/events?limit=200").await;
        assert_eq!(code, StatusCode::OK, "{r}");
        r["items"].as_array().unwrap().iter().find(|e| e["event_id"] == event_id).cloned().unwrap()
    }

    async fn status(&mut self, event_id: &str) -> String {
        self.event(event_id).await["status"].as_str().unwrap().to_string()
    }

    async fn ticket(&mut self, event_id: &str) -> i64 {
        let e = self.event(event_id).await;
        e["ticket_number"].as_i64().unwrap_or_else(|| panic!("нет заявки: {e}"))
    }

    async fn resolve(&mut self, event_id: &str, body: Value) {
        let id = self.event(event_id).await["id"].as_str().unwrap().to_string();
        let (code, b) = self.admin.post(&format!("/api/admin/helpdesk/hr/events/{id}/resolve"), body).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
        self.tick().await;
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.core.db).await.unwrap()
    }

    async fn day(&self, offset: i32) -> String {
        sqlx::query_scalar("SELECT ((now() AT TIME ZONE 'Europe/Moscow')::date + $1)::text")
            .bind(offset)
            .fetch_one(&self.core.db)
            .await
            .unwrap()
    }

    fn disabled(&self, sn: &str) -> bool {
        self.dir.snapshot().iter().any(|u| u.sn.as_deref() == Some(sn) && u.uac & 2 != 0)
    }
}

const EVENTS: &str = "/api/helpdesk/hr/events";
const TICKETS: &str = "SELECT count(*) FROM tickets";

async fn call(app: Router, method: Method, uri: &str, key: &str, body: String) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, "application/json");
    if !key.is_empty() {
        req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    let mut req = req.body(Body::from(body)).unwrap();
    req.extensions_mut().insert(ConnectInfo("10.0.0.2:5000".parse::<SocketAddr>().unwrap()));
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn dismissal(event_id: &str, number: &str, sn: &str, date: &str) -> Value {
    json!({"event_id": event_id, "kind": "dismissal", "employee_id": number, "last_name": sn, "first_name": "Иван",
           "date": date})
}

#[test]
fn hr_events() {
    run(acceptance);
}

#[test]
fn hr_order_and_limits() {
    run(order_and_limits);
}

fn run<F: Future<Output = ()> + 'static>(test: fn() -> F) {
    // Приёмка длинная: в отладочной сборке её future не помещается в стек потока теста по умолчанию (2 МБ).
    let worker = std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().expect("среда tokio").block_on(test())
        })
        .expect("поток теста");
    if let Err(e) = worker.join() {
        std::panic::resume_unwind(e);
    }
}

async fn acceptance() {
    let Some(mut e) = env("main").await else { return };
    let mut eng1 = e.engineer("eng1").await;
    let mut eng2 = e.engineer("eng2").await;
    let mut boss = Browser::login(&e.app, "boss").await;
    let (today, past, soon, later) = (e.day(0).await, e.day(-1).await, e.day(5).await, e.day(9).await);

    // ---------------------------------------------------------------- Ключ
    let new_key = json!({"name": "Кадровая система", "days": 30});
    let (code, _) = eng1.post("/api/admin/helpdesk/hr/keys", new_key.clone()).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "ключи — только с правом на настройки");
    let (code, k) = e.admin.post("/api/admin/helpdesk/hr/keys", new_key.clone()).await;
    assert_eq!(code, StatusCode::CREATED, "{k}");
    let key = k["key"].as_str().unwrap().to_string();
    let event = json!({"events": [dismissal("D-1", "0001", "СотрудниковА", &soon)]});
    let (code, b) = e.api(Method::POST, EVENTS, &key, &event).await;
    assert_eq!((code, b["error"].as_str()), (StatusCode::FORBIDDEN, Some("hr_disabled")), "по умолчанию выключено");
    e.settings(true, 10).await;
    for bad in ["", "pult_hr_чужой", "pult_hr_unknown", "pult_mon_x"] {
        assert_eq!(e.api(Method::POST, EVENTS, bad, &event).await.0, StatusCode::UNAUTHORIZED, "{bad}");
    }
    // Ключ не даёт доступа ни к чему другому.
    for (m, uri) in [
        (Method::GET, "/api/me"),
        (Method::GET, "/api/helpdesk/tickets"),
        (Method::GET, "/api/admin/helpdesk/hr"),
        (Method::GET, "/api/admin/helpdesk/hr/events"),
        (Method::POST, "/api/admin/helpdesk/hr/events/release"),
        (Method::POST, "/api/helpdesk/tickets"),
        (Method::POST, "/api/helpdesk/monitoring/alerts"),
    ] {
        let (code, b) = e.api(m.clone(), uri, &key, &json!({"ids": [], "title": "x"})).await;
        assert!(matches!(code, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN), "{m} {uri}: {code} {b}");
    }
    // Сеанс человека вместо ключа не годится: принимается только ключ.
    assert_eq!(e.admin.post(EVENTS, event.clone()).await.0, StatusCode::UNAUTHORIZED);
    let (_, st) = e.admin.get("/api/admin/helpdesk/hr").await;
    assert!(!st.to_string().contains(&key), "ключ хранится хешем и больше не показывается");

    // ---------------------------------------------------------------- Увольнение: сопоставление и согласование
    for code in ["offboarding", "onboarding", "transfer", "temporary"] {
        e.shipped(code, true).await;
    }
    let before = e.count(TICKETS).await;
    let d1 = dismissal("D-1", "0001", "СотрудниковА", &soon);
    // Гонка: то же событие десятью запросами сразу — одно событие.
    let body = json!({"events": [d1]}).to_string();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let (app, key, body) = (e.app.clone(), key.clone(), body.clone());
        set.spawn(async move { call(app, Method::POST, EVENTS, &key, body).await });
    }
    let mut results = Vec::new();
    while let Some(r) = set.join_next().await {
        let (code, b) = r.unwrap();
        assert_eq!(code, StatusCode::OK, "{b}");
        results.push(b["results"][0]["result"].as_str().unwrap().to_string());
    }
    results.sort();
    assert_eq!((results[0].as_str(), results[1].as_str(), results[9].as_str()), ("accepted", "unchanged", "unchanged"));
    e.tick().await;
    // По ФИО никто не подобран, хотя сотрудник с такой фамилией один.
    let ev = e.event("D-1").await;
    assert_eq!((ev["status"].as_str(), ev["needs_confirm"].as_bool()), (Some("review"), Some(false)), "{ev}");
    assert_eq!(e.count(TICKETS).await, before, "заявки нет");
    let emp1 = e.person("emp1").await;
    e.resolve("D-1", json!({"person_id": emp1})).await;
    let n = e.ticket("D-1").await;
    assert_eq!(e.count(TICKETS).await, before + 1);
    let r = eng1.run(n).await;
    assert_eq!((r["source"].as_str(), r["status"].as_str()), (Some("hr"), Some("waiting")), "{r}");
    // Выпустивший ключ и разобравший событие свой же шаг не согласует.
    let step = r["steps"][0]["id"].as_str().unwrap().to_string();
    let (code, _) =
        e.admin.post(&format!("/api/helpdesk/scenario-steps/{step}/decide"), json!({"approve": true})).await;
    assert!(!code.is_success(), "{code}");
    // Повторы и параллельный разбор второй заявки не создают.
    assert_eq!(e.submit(&key, d1.clone()).await, "unchanged");
    let (a, b) = tokio::join!(hr::tick(&e.core), hr::tick(&e.core));
    a.and(b).unwrap();
    assert_eq!(e.count(TICKETS).await, before + 1);
    // Под тем же ключом другой человек или другой вид — конфликт.
    assert_eq!(e.submit(&key, dismissal("D-1", "0002", "СотрудниковБ", &soon)).await, "conflict");

    // ---------------------------------------------------------------- Перенос и отмена до начала
    assert_eq!(e.submit(&key, dismissal("D-1", "0001", "СотрудниковА", &later)).await, "updated");
    assert_eq!(eng1.run(n).await["status"], "cancelled", "прежний запуск прекращён сразу");
    e.tick().await;
    assert_eq!((e.ticket("D-1").await, e.count(TICKETS).await), (n, before + 1), "та же заявка");
    let (_, runs) = eng1.get(&format!("/api/helpdesk/tickets/{n}/scenarios")).await;
    let states: Vec<_> = runs.as_array().unwrap().iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!((states.len(), states.iter().filter(|s| **s == "waiting").count()), (2, 1), "{runs}");
    let day: String = sqlx::query_scalar("SELECT form_answers->>'last_day' FROM tickets WHERE number = $1")
        .bind(n)
        .fetch_one(&e.core.db)
        .await
        .unwrap();
    assert_eq!(day, later);
    assert_eq!(e.submit(&key, json!({"event_id": "D-1", "cancelled": true})).await, "cancelled");
    assert_eq!(e.submit(&key, json!({"event_id": "D-1", "cancelled": true})).await, "unchanged");
    assert_eq!(e.submit(&key, json!({"event_id": "нет-такого", "cancelled": true})).await, "not_found");
    e.tick().await;
    let (_, runs) = eng1.get(&format!("/api/helpdesk/tickets/{n}/scenarios")).await;
    assert!(runs.as_array().unwrap().iter().all(|r| r["status"] == "cancelled"), "{runs}");
    assert!(!e.disabled("СотрудниковА"));
    // Пришло снова после отмены — решает человек; подтвердил — та же заявка.
    assert_eq!(e.submit(&key, d1.clone()).await, "updated");
    e.tick().await;
    assert_eq!(e.status("D-1").await, "review");
    e.resolve("D-1", json!({"confirm": true})).await;
    assert_eq!((e.status("D-1").await.as_str(), e.ticket("D-1").await), ("ticket", n));

    // ---------------------------------------------------------------- Уже начато: запись, без отката
    e.link("0002", "emp2").await;
    assert_eq!(e.submit(&key, dismissal("D-2", "0002", "СотрудниковБ", &past)).await, "accepted");
    e.tick().await;
    let n2 = e.ticket("D-2").await;
    let r = eng1.run(n2).await;
    eng2.decide(&r["steps"][0]).await;
    pump(&e.core).await;
    let op: Uuid =
        sqlx::query_scalar("SELECT id FROM directory_operations WHERE kind = 'user.offboard' AND status = 'approval'")
            .fetch_one(&e.core.db)
            .await
            .unwrap();
    let (code, d) = eng1.post(&format!("/api/directory/operations/{op}/decision"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::OK, "{d}");
    pump(&e.core).await;
    assert!(e.disabled("СотрудниковБ"), "увольнение выполнено после согласований");
    assert_eq!(e.submit(&key, json!({"event_id": "D-2", "cancelled": true})).await, "too_late");
    assert_eq!(e.submit(&key, json!({"event_id": "D-2", "cancelled": true})).await, "unchanged");
    e.tick().await;
    assert!(e.disabled("СотрудниковБ"), "без отката");
    assert_eq!(e.event("D-2").await["late"], "cancelled");
    let late = e.count("SELECT count(*) FROM ticket_comments WHERE body LIKE '%изменения в AD уже начаты%'").await;
    assert_eq!(late, 1, "одна запись в заявке");
    assert_eq!(e.count("SELECT count(*) FROM notifications WHERE kind = 'helpdesk.hr_late'").await, 1);

    // ---------------------------------------------------------------- Особые учётки: только вручную
    for (i, (login, sn)) in
        [("admin", "Админов"), ("vip", "Директоров"), ("svc-pult-writer", "Служебный")].into_iter().enumerate()
    {
        let (id, number) = (format!("S-{i}"), format!("90{i}"));
        e.link(&number, login).await;
        assert_eq!(e.submit(&key, dismissal(&id, &number, sn, &past)).await, "accepted");
        e.tick().await;
        let ev = e.event(&id).await;
        assert!(ev["reason"].as_str().unwrap_or_default().contains("вручную"), "{login}: {ev}");
        e.resolve(&id, json!({"confirm": true})).await;
        assert_eq!(e.status(&id).await, "review", "{login}: подтверждением не обойти");
    }
    // Учётка стала привилегированной после согласования — операция не выполняется.
    e.link("0003", "emp3").await;
    e.submit(&key, dismissal("D-3", "0003", "СотрудниковВ", &past)).await;
    e.tick().await;
    let n3 = e.ticket("D-3").await;
    sqlx::query("UPDATE ad_accounts SET is_protected = true WHERE sam_account_name = 'emp3'")
        .execute(&e.core.db)
        .await
        .unwrap();
    let r = eng1.run(n3).await;
    eng2.decide(&r["steps"][0]).await;
    pump(&e.core).await;
    assert_eq!(eng1.run(n3).await["status"], "cancelled");
    assert!(!e.disabled("СотрудниковВ"));
    // Другая фамилия — вопрос человеку; второй номер того же сотрудника — тоже.
    e.link("0004", "emp4").await;
    e.submit(&key, dismissal("D-4", "0004", "Петров", &soon)).await;
    e.tick().await;
    let ev = e.event("D-4").await;
    assert_eq!((ev["status"].as_str(), ev["needs_confirm"].as_bool()), (Some("review"), Some(true)), "{ev}");
    e.link("0004-2", "emp4").await;
    e.resolve("D-4", json!({"confirm": true})).await;
    assert_eq!(e.status("D-4").await, "review", "каждое сомнение подтверждается отдельно");
    e.resolve("D-4", json!({"confirm": true})).await;
    assert_eq!(e.status("D-4").await, "ticket");

    // ---------------------------------------------------------------- Сценарий без согласования или выключен
    e.link("0005", "emp5").await;
    e.shipped("offboarding", false).await;
    e.submit(&key, dismissal("D-5", "0005", "СотрудниковД", &soon)).await;
    e.tick().await;
    assert_eq!(e.event("D-5").await["reason"], "Сценарий выключен.");
    e.shipped("offboarding", true).await;
    sqlx::query(
        "UPDATE scenario_versions v SET steps = (SELECT jsonb_agg(s) FROM jsonb_array_elements(v.steps) s WHERE s->>'kind' <> 'approval')
           FROM scenarios c WHERE c.id = v.scenario_id AND c.code = 'offboarding' AND v.version = c.version",
    )
    .execute(&e.core.db)
    .await
    .unwrap();
    e.resolve("D-5", json!({})).await;
    let ev = e.event("D-5").await;
    assert!(ev["reason"].as_str().unwrap_or_default().contains("нет согласования"), "{ev}");
    assert_eq!(ev["ticket_number"], Value::Null);
    sqlx::query(
        "UPDATE scenario_versions v SET steps = o.steps FROM scenarios c, scenario_versions o
          WHERE c.id = v.scenario_id AND c.code = 'offboarding' AND v.version = c.version
            AND o.scenario_id = c.id AND o.version = 1",
    )
    .execute(&e.core.db)
    .await
    .unwrap();

    // ---------------------------------------------------------------- Приём
    let hire = json!({"event_id": "H-1", "kind": "hire", "employee_id": "0100", "last_name": "Новиков",
                      "first_name": "Никита", "department": "Отдел склада", "position": "Кладовщик", "room": "101",
                      "manager_id": "0200", "date": today, "groups": ["Администраторы"], "scenario_id": "x",
                      "profile": "Чужой", "approver": "x"});
    assert_eq!(e.submit(&key, hire.clone()).await, "accepted");
    e.tick().await;
    assert!(e.event("H-1").await["reason"].as_str().unwrap().contains("Руководитель"));
    let boss_id = e.person("boss").await;
    e.resolve("H-1", json!({"manager_id": boss_id})).await;
    let n = e.ticket("H-1").await;
    let answers: Value = sqlx::query_scalar("SELECT form_answers FROM tickets WHERE number = $1")
        .bind(n)
        .fetch_one(&e.core.db)
        .await
        .unwrap();
    let want = json!({"last_name": "Новиков", "first_name": "Никита", "profile": "Склад", "position": "Кладовщик",
                      "room": "101", "manager": boss_id, "start": today});
    assert_eq!(answers, want, "профиль — по подразделению, лишнее из запроса не попало никуда");
    let stored: Value =
        sqlx::query_scalar("SELECT data FROM hr_events WHERE event_id = 'H-1'").fetch_one(&e.core.db).await.unwrap();
    assert!(stored.get("groups").is_none() && stored.get("approver").is_none(), "{stored}");
    let r = eng1.run(n).await;
    boss.decide(&r["steps"][0]).await;
    pump(&e.core).await;
    let r = eng1.run(n).await;
    eng2.decide(&r["steps"][1]).await;
    pump(&e.core).await;
    assert!(
        e.dir.snapshot().iter().any(|u| u.sn.as_deref() == Some("Новиков")),
        "учётка создана: {}",
        eng1.run(n).await
    );
    e.tick().await;
    let number: String = sqlx::query_scalar(
        "SELECT h.employee_id FROM hr_employees h JOIN persons p ON p.id = h.person_id WHERE p.last_name = 'Новиков'",
    )
    .fetch_one(&e.core.db)
    .await
    .unwrap();
    assert_eq!(number, "0100", "номер связан с созданной учёткой");
    // Тёзка — вопрос человеку; неизвестное подразделение — разбор.
    let mut twin = hire.clone();
    (twin["event_id"], twin["employee_id"]) = (json!("H-2"), json!("0101"));
    e.submit(&key, twin).await;
    let mut lost = hire.clone();
    (lost["event_id"], lost["employee_id"], lost["last_name"], lost["department"]) =
        (json!("H-3"), json!("0102"), json!("Иной"), json!("Склад"));
    e.submit(&key, lost).await;
    e.tick().await;
    assert_eq!(e.event("H-2").await["needs_confirm"], true);
    let ev = e.event("H-3").await;
    assert!(ev["reason"].as_str().unwrap_or_default().contains("профил"), "имя профиля источник не задаёт: {ev}");

    // ---------------------------------------------------------------- CSV: предпросмотр, кодировка, лавина
    let file = |text: &str| {
        let bytes: Vec<u8> = text
            .chars()
            .map(|c| match c {
                c if c.is_ascii() => c as u8,
                c => u8::try_from(u32::from(c) - 0x0410 + 0xC0).unwrap(),
            })
            .collect();
        base64::engine::general_purpose::STANDARD.encode(bytes)
    };
    e.settings(true, 3).await;
    for i in 6..=9 {
        e.link(&format!("000{i}"), &format!("emp{i}")).await;
    }
    let mut csv = "event_id;kind;employee_id;last_name;first_name;date\n".to_string();
    for i in 6..=9 {
        csv += &format!("C-{i};Увольнение;000{i};{};Иван;{soon}\n", surname(i));
    }
    csv +=
        "C-x;Увольнение;0006;Сотрудников;Иван;когда-нибудь\nC-6;Увольнение;0006;Сотрудников;Иван;2026-01-01;лишнее\n";
    let events = e.count("SELECT count(*) FROM hr_events").await;
    let (code, _) = eng1.post("/api/admin/helpdesk/hr/csv", json!({"file": file(&csv)})).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, p) = e.admin.post("/api/admin/helpdesk/hr/csv", json!({"file": file(&csv)})).await;
    assert_eq!(code, StatusCode::OK, "{p}");
    let rows = p["rows"].as_array().unwrap();
    let results: Vec<_> = rows.iter().map(|r| r["result"].as_str().unwrap()).collect();
    assert_eq!(results, ["accepted", "accepted", "accepted", "accepted", "invalid", "invalid"], "{p}");
    assert_eq!((rows[4]["line"].as_i64(), rows[4]["message"].is_string()), (Some(6), true));
    assert_eq!(e.count("SELECT count(*) FROM hr_events").await, events, "предпросмотр ничего не пишет");
    let tickets = e.count(TICKETS).await;
    // Файл с тех пор изменился — снова только проверка.
    let other = json!({"file": file(&format!("{csv}\n")), "confirm": p["hash"]});
    let (code, o) = e.admin.post("/api/admin/helpdesk/hr/csv", other).await;
    assert_eq!((code, o["applied"].as_bool()), (StatusCode::OK, Some(false)), "{o}");
    assert_eq!(e.count("SELECT count(*) FROM hr_events").await, events);
    let body = json!({"file": file(&csv), "confirm": p["hash"]});
    let (code, p) = e.admin.post("/api/admin/helpdesk/hr/csv", body).await;
    assert_eq!((code, p["applied"].as_bool()), (StatusCode::OK, Some(true)), "{p}");
    e.tick().await;
    assert_eq!(e.count(TICKETS).await, tickets, "массовое увольнение ждёт администратора");
    assert_eq!(e.count("SELECT count(*) FROM hr_events WHERE status = 'held'").await, 4);
    assert_eq!(e.count("SELECT count(*) FROM notifications WHERE kind = 'helpdesk.hr_held'").await, 1);
    e.tick().await;
    assert_eq!(e.count(TICKETS).await, tickets, "повторный разбор их не пропускает");
    let (_, st) = e.admin.get("/api/admin/helpdesk/hr").await;
    assert_eq!(st["held"], json!({"hire": 0, "dismissal": 4, "transfer": 0}));
    // Подтверждается ровно то число, которое видел человек.
    let release = |count: i64| json!({"kind": "dismissal", "count": count});
    let (code, b) = e.admin.post("/api/admin/helpdesk/hr/events/release", release(2)).await;
    assert_eq!((code, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some("held_changed")), "{b}");
    assert_eq!(e.count("SELECT count(*) FROM hr_events WHERE status = 'held'").await, 4);
    let (code, b) = e.admin.post("/api/admin/helpdesk/hr/events/release", release(4)).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    e.tick().await;
    assert_eq!(e.count(TICKETS).await, tickets + 4);

    // ---------------------------------------------------------------- Срок хранения
    let id = e.event("S-0").await["id"].as_str().unwrap().to_string();
    let (code, _) = e.admin.post(&format!("/api/admin/helpdesk/hr/events/{id}/dismiss"), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT);
    sqlx::query(
        "UPDATE hr_events SET updated_at = now() - interval '2 years',
                data = jsonb_set(data, '{date}', to_jsonb((now() - interval '1 year')::date::text))
          WHERE event_id IN ('S-0', 'S-1', 'C-6')",
    )
    .execute(&e.core.db)
    .await
    .unwrap();
    e.tick().await;
    assert_eq!(e.count("SELECT count(*) FROM hr_events WHERE event_id = 'S-0'").await, 0);
    assert_eq!(e.status("C-6").await, "ticket", "событие с идущим сценарием остаётся");
    assert_eq!(e.status("S-1").await, "review", "неразобранное не удаляется");
    let reminders = "SELECT count(*) FROM notifications WHERE kind = 'helpdesk.hr_waiting'";
    assert_eq!(e.count(reminders).await, 1, "о нём напоминают");
    sqlx::query("UPDATE notifications SET read_at = now()").execute(&e.core.db).await.unwrap();
    e.tick().await;
    assert_eq!(e.count(reminders).await, 1, "не чаще раза в неделю");
    sqlx::query("UPDATE notifications SET created_at = now() - interval '8 days'").execute(&e.core.db).await.unwrap();
    e.tick().await;
    assert_eq!(e.count(reminders).await, 2);

    // ---------------------------------------------------------------- Личное — только в самих событиях
    let leaks = e
        .count("SELECT count(*) FROM audit_log WHERE action LIKE 'hr.%' AND (details::text LIKE '%Сотрудников%' OR details::text LIKE '%0001%')")
        .await;
    assert_eq!(leaks, 0, "в аудите нет ФИО и табельных номеров");

    // ---------------------------------------------------------------- Пределы и срок ключа
    let many = json!({"events": vec![json!({"event_id": "X"}); 101]});
    assert_eq!(e.api(Method::POST, EVENTS, &key, &many).await.0, StatusCode::BAD_REQUEST);
    let big = json!({"events": [{"event_id": "X".repeat(300 * 1024)}]});
    assert_eq!(e.api(Method::POST, EVENTS, &key, &big).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    let pair = json!({"events": [{"event_id": "Z", "cancelled": true}, {"event_id": "Z", "cancelled": true}, 5]});
    let (_, b) = e.api(Method::POST, EVENTS, &key, &pair).await;
    let results: Vec<_> = b["results"].as_array().unwrap().iter().map(|r| r["result"].as_str().unwrap()).collect();
    assert_eq!(results, ["not_found", "invalid", "invalid"], "{b}");
    sqlx::query("UPDATE hr_keys SET window_started_at = now(), window_count = 60").execute(&e.core.db).await.unwrap();
    assert_eq!(e.api(Method::POST, EVENTS, &key, &event).await.0, StatusCode::TOO_MANY_REQUESTS);
    sqlx::query("UPDATE hr_keys SET window_count = 0, expires_at = now()").execute(&e.core.db).await.unwrap();
    assert_eq!(e.api(Method::POST, EVENTS, &key, &event).await.0, StatusCode::UNAUTHORIZED, "срок вышел");
    let (_, k) = e.admin.post("/api/admin/helpdesk/hr/keys", new_key).await;
    let key = k["key"].as_str().unwrap().to_string();
    assert_eq!(e.submit(&key, json!({"event_id": "Z", "cancelled": true})).await, "not_found");
    let (code, _) =
        e.admin.send(Method::DELETE, &format!("/api/admin/helpdesk/hr/keys/{}", k["id"].as_str().unwrap()), None).await;
    assert_eq!(code, StatusCode::NO_CONTENT);
    assert_eq!(e.api(Method::POST, EVENTS, &key, &event).await.0, StatusCode::UNAUTHORIZED, "отозван");
}

/// Порядок и повторы: отмена раньше события, перевод раньше приёма, повторный приём, сбой на одном событии пачки;
/// предел заявок — по созданным за сутки; руководитель из события не заменяет инженера.
async fn order_and_limits() {
    let Some(mut e) = env("order").await else { return };
    let mut eng1 = e.engineer("eng1").await;
    let mut eng2 = e.engineer("eng2").await;
    let mut boss = Browser::login(&e.app, "boss").await;
    let (today, past, soon) = (e.day(0).await, e.day(-1).await, e.day(5).await);
    let (_, k) = e.admin.post("/api/admin/helpdesk/hr/keys", json!({"name": "Кадры", "days": 30})).await;
    let key = k["key"].as_str().unwrap().to_string();
    e.settings(true, 10).await;
    for code in ["offboarding", "onboarding", "transfer", "temporary"] {
        e.shipped(code, true).await;
    }
    e.link("0200", "boss").await;
    let boss_id = e.person("boss").await;
    let staff = |id: &str, kind: &str, number: &str, last: &str, first: &str, date: &str| {
        json!({"event_id": id, "kind": kind, "employee_id": number, "last_name": last, "first_name": first,
               "department": "Отдел склада", "position": "Кладовщик", "manager_id": "0200", "date": date})
    };

    // ---------------------------------------------------------------- Отмена раньше события
    let cancel = |id: &str| json!({"event_id": id, "cancelled": true});
    e.link("0001", "emp1").await;
    assert_eq!(e.submit(&key, cancel("E-1")).await, "not_found");
    assert_eq!(e.submit(&key, dismissal("E-1", "0001", "СотрудниковА", &soon)).await, "cancelled");
    e.tick().await;
    let ev = e.event("E-1").await;
    assert_eq!((ev["status"].as_str(), &ev["ticket_number"]), (Some("cancelled"), &Value::Null), "{ev}");

    // ---------------------------------------------------------------- Пачка с испорченными событиями
    sqlx::raw_sql(
        "CREATE FUNCTION broken() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE 'сбой'; END $$;
         CREATE TRIGGER broken BEFORE INSERT ON hr_events FOR EACH ROW WHEN (NEW.event_id = 'B-2') EXECUTE FUNCTION broken()",
    )
    .execute(&e.core.db)
    .await
    .unwrap();
    let mut odd = staff("B-1", "hire", "0301", "Иванов", "Иван", &soon);
    odd["department"] = json!("Отдел\0склада");
    e.link("0003", "emp3").await;
    let batch = json!({"events": [odd, {"event_id": 77, "kind": "hire"},
                                  dismissal("B-2", "0002", "СотрудниковБ", &soon),
                                  dismissal("B-3", "0003", "сотрудниковв", &soon)]});
    let (code, b) = e.api(Method::POST, EVENTS, &key, &batch).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    let got: Vec<_> = b["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["event_id"].as_str().unwrap(), r["result"].as_str().unwrap()))
        .collect();
    assert_eq!(got, [("B-1", "invalid"), ("77", "invalid"), ("B-2", "failed"), ("B-3", "accepted")], "{b}");
    sqlx::query("DROP TRIGGER broken ON hr_events").execute(&e.core.db).await.unwrap();
    let (_, b) = e.api(Method::POST, EVENTS, &key, &batch).await;
    assert_eq!(
        (b["results"][2]["result"].as_str(), b["results"][3]["result"].as_str()),
        (Some("accepted"), Some("unchanged"))
    );
    e.tick().await;
    // Заявка названа по справочнику, а не по событию.
    let n = e.ticket("B-3").await;
    let title: String =
        sqlx::query_scalar("SELECT title FROM tickets WHERE number = $1").bind(n).fetch_one(&e.core.db).await.unwrap();
    assert!(title.contains("СотрудниковВ Иван"), "{title}");
    // Фамилия та же, имя другое — вопрос человеку.
    e.link("0004", "emp4").await;
    let mut other = dismissal("B-4", "0004", "СотрудниковГ", &soon);
    other["first_name"] = json!("Пётр");
    e.submit(&key, other).await;
    e.tick().await;
    let ev = e.event("B-4").await;
    assert_eq!((ev["status"].as_str(), ev["needs_confirm"].as_bool()), (Some("review"), Some(true)), "{ev}");

    // Запуск, который начал инженер, отмена события не прекращает.
    let step = json!({"kind": "checklist", "title": "Пропуск",
                      "params": {"title": {"from": "const", "value": "Забрать пропуск"}}});
    let (code, s) = e
        .admin
        .post("/api/admin/helpdesk/scenarios", json!({"name": "Пропуск", "is_active": true, "steps": [step]}))
        .await;
    assert_eq!(code, StatusCode::CREATED, "{s}");
    let uri = format!("/api/helpdesk/tickets/{n}/scenarios");
    let (code, b) = eng1.post(&uri, json!({"scenario_id": s["id"]})).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    pump(&e.core).await;
    assert_eq!(e.submit(&key, cancel("B-3")).await, "cancelled");
    let (_, runs) = eng1.get(&uri).await;
    let state =
        |source: &str| runs.as_array().unwrap().iter().find(|r| r["source"] == source).unwrap()["status"].clone();
    assert_eq!((state("hr"), state("manual")), (json!("cancelled"), json!("waiting")), "{runs}");

    // ---------------------------------------------------------------- Перевод раньше приёма; согласования; поздние данные
    e.submit(&key, staff("T-1", "transfer", "0300", "Новиков", "Никита", &soon)).await;
    e.tick().await;
    assert!(e.event("T-1").await["reason"].as_str().unwrap_or_default().contains("не связан"));
    e.submit(&key, staff("H-1", "hire", "0300", "Новиков", "Никита", &today)).await;
    e.tick().await;
    let n = e.ticket("H-1").await;
    let created = |e: &Env, sn: &str| e.dir.snapshot().iter().filter(|u| u.sn.as_deref() == Some(sn)).count();
    boss.decide(&eng1.run(n).await["steps"][0]).await;
    pump(&e.core).await;
    let r = eng1.run(n).await;
    let second = format!("/api/helpdesk/scenario-steps/{}/decide", r["steps"][1]["id"].as_str().unwrap());
    let (code, _) = boss.post(&second, json!({"approve": true})).await;
    assert!(!code.is_success(), "руководитель из события не заменяет инженера: {code}");
    pump(&e.core).await;
    assert_eq!(created(&e, "Новиков"), 0);
    eng2.decide(&r["steps"][1]).await;
    pump(&e.core).await;
    assert_eq!(created(&e, "Новиков"), 1);
    let moved = staff("H-1", "hire", "0300", "Новиков", "Никита", &soon);
    assert_eq!(e.submit(&key, moved).await, "too_late");
    let ev = e.event("H-1").await;
    assert_eq!((ev["late"].as_str(), ev["date"].as_str()), (Some("changed"), Some(today.as_str())), "{ev}");
    e.tick().await;
    e.resolve("T-1", json!({})).await;
    let answers: Value = sqlx::query_scalar("SELECT form_answers FROM tickets WHERE number = $1")
        .bind(e.ticket("T-1").await)
        .fetch_one(&e.core.db)
        .await
        .unwrap();
    let who: Uuid = sqlx::query_scalar("SELECT person_id FROM hr_employees WHERE employee_id = '0300'")
        .fetch_one(&e.core.db)
        .await
        .unwrap();
    assert_eq!(
        answers,
        json!({"who": who, "profile": "Склад", "position": "Кладовщик", "manager": boss_id, "date": soon})
    );

    // ---------------------------------------------------------------- Временный приём; связь человека не перезаписывается
    let mut temp = staff("H-2", "hire", "0400", "Временнов", "Тимур", &today);
    (temp["temporary"], temp["end_date"]) = (json!(true), json!(soon));
    e.submit(&key, temp).await;
    e.tick().await;
    let n = e.ticket("H-2").await;
    let r = eng1.run(n).await;
    assert_eq!(r["scenario_name"], "Временный сотрудник или подрядчик");
    let emp5 = e.person("emp5").await;
    e.link("0400", "emp5").await;
    sqlx::query("UPDATE hr_employees SET linked_by = (SELECT id FROM users LIMIT 1) WHERE employee_id = '0400'")
        .execute(&e.core.db)
        .await
        .unwrap();
    boss.decide(&r["steps"][0]).await;
    pump(&e.core).await;
    eng2.decide(&eng1.run(n).await["steps"][1]).await;
    pump(&e.core).await;
    assert_eq!(created(&e, "Временнов"), 1, "{}", eng1.run(n).await);
    e.tick().await;
    let still: Uuid = sqlx::query_scalar("SELECT person_id FROM hr_employees WHERE employee_id = '0400'")
        .fetch_one(&e.core.db)
        .await
        .unwrap();
    assert_eq!(still, emp5);
    let ev = e.event("H-2").await;
    assert!(ev["reason"].as_str().unwrap_or_default().contains("вручную"), "{ev}");
    assert_eq!(ev["status"], "ticket");

    // ---------------------------------------------------------------- Повторный приём уволенного
    e.link("0006", "emp6").await;
    let old = e.person("emp6").await;
    e.submit(&key, dismissal("R-1", "0006", "СотрудниковЕ", &past)).await;
    e.tick().await;
    let n = e.ticket("R-1").await;
    eng2.decide(&eng1.run(n).await["steps"][0]).await;
    pump(&e.core).await;
    let op: Uuid =
        sqlx::query_scalar("SELECT id FROM directory_operations WHERE kind = 'user.offboard' AND status = 'approval'")
            .fetch_one(&e.core.db)
            .await
            .unwrap();
    let (code, d) = eng1.post(&format!("/api/directory/operations/{op}/decision"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::OK, "{d}");
    pump(&e.core).await;
    assert!(e.disabled("СотрудниковЕ"));
    e.submit(&key, staff("R-2", "hire", "0006", "СотрудниковЕ", "Иван", &today)).await;
    e.tick().await;
    let ev = e.event("R-2").await;
    assert_eq!((ev["status"].as_str(), ev["needs_confirm"].as_bool()), (Some("review"), Some(true)), "{ev}");
    e.resolve("R-2", json!({"confirm": true})).await;
    let n = e.ticket("R-2").await;
    boss.decide(&eng1.run(n).await["steps"][0]).await;
    pump(&e.core).await;
    eng2.decide(&eng1.run(n).await["steps"][1]).await;
    pump(&e.core).await;
    assert_eq!(created(&e, "СотрудниковЕ"), 2, "новая учётка, прежняя не включена: {}", eng1.run(n).await);
    e.tick().await;
    let new: Uuid = sqlx::query_scalar("SELECT person_id FROM hr_employees WHERE employee_id = '0006'")
        .fetch_one(&e.core.db)
        .await
        .unwrap();
    assert_ne!(new, old, "номер — за новой учёткой");

    // ---------------------------------------------------------------- Предел: подать и отменить по кругу не помогает
    let yesterday = "UPDATE hr_events SET queued_at = queued_at - interval '25 hours'";
    sqlx::query(yesterday).execute(&e.core.db).await.unwrap();
    e.settings(true, 3).await;
    e.link("0007", "emp7").await;
    for i in 1..=3 {
        let id = format!("L-{i}");
        e.submit(&key, dismissal(&id, "0007", "СотрудниковЖ", &soon)).await;
        e.tick().await;
        assert_eq!(e.status(&id).await, "ticket");
        assert_eq!(e.submit(&key, cancel(&id)).await, "cancelled");
    }
    e.submit(&key, dismissal("L-4", "0007", "СотрудниковЖ", &soon)).await;
    e.tick().await;
    assert_eq!(e.status("L-4").await, "held");
    // На следующий день новые события идут дальше, задержанное ждёт человека.
    sqlx::query(yesterday).execute(&e.core.db).await.unwrap();
    e.link("0008", "emp8").await;
    e.submit(&key, dismissal("L-5", "0008", "СотрудниковЗ", &soon)).await;
    e.tick().await;
    assert_eq!((e.status("L-5").await.as_str(), e.status("L-4").await.as_str()), ("ticket", "held"));

    // ---------------------------------------------------------------- CSV: кавычки и переводы строк
    let csv = format!(
        "\u{feff}event_id,kind,employee_id,last_name,first_name,department,position,manager_id,date\r\n\
         Q-1,hire,0500,Кавычкин,Кирилл,\"Отдел\nсклада\",\"Кладовщик \"\"старший\"\", ночной\",0200,{soon}\r\n\
         Q-2,hire,0501,Кавычкин,\"Павел\",,,0200,{soon}\r\n"
    );
    let file = base64::engine::general_purpose::STANDARD.encode(csv);
    let (code, p) = e.admin.post("/api/admin/helpdesk/hr/csv", json!({"file": file})).await;
    assert_eq!(code, StatusCode::OK, "{p}");
    let rows: Vec<_> = p["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["line"].as_i64().unwrap(), r["result"].as_str().unwrap()))
        .collect();
    assert_eq!(rows, [(2, "accepted"), (4, "invalid")], "{p}");
    let (_, p) = e.admin.post("/api/admin/helpdesk/hr/csv", json!({"file": file, "confirm": p["hash"]})).await;
    assert_eq!(p["applied"], true, "{p}");
    let ev = e.event("Q-1").await;
    assert_eq!((&ev["department"], &ev["position"]), (&json!("Отдел склада"), &json!("Кладовщик \"старший\", ночной")));

    // ---------------------------------------------------------------- Создатель ключа отключён: ключ работает
    sqlx::query(
        "WITH b AS (UPDATE users u SET is_active = false FROM ad_accounts a
                     WHERE a.id = u.ad_account_id AND a.sam_account_name = 'boss' RETURNING u.id)
         UPDATE hr_keys SET created_by = (SELECT id FROM b)",
    )
    .execute(&e.core.db)
    .await
    .unwrap();
    e.tick().await;
    sqlx::query("UPDATE notifications SET read_at = now()").execute(&e.core.db).await.unwrap();
    e.tick().await;
    assert_eq!(e.count("SELECT count(*) FROM notifications WHERE kind = 'helpdesk.hr_key_owner'").await, 1);
    let (_, st) = e.admin.get("/api/admin/helpdesk/hr").await;
    assert_eq!(st["keys"][0]["owner_disabled"], true, "{st}");
    assert_eq!(e.submit(&key, cancel("Z")).await, "not_found");
}
