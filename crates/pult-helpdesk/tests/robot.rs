//! Робот исполнения, этап Р1 (ADR-0008), на настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.
//!
//! Сценарии: согласование → робот выдаёт (группа AD) → предупреждение о сроке → срок вышел → робот забрал;
//! «Забрать доступ» сотрудником; «Остановить робота»; лимит в час; робот без разрешения получает отказ;
//! ручной ресурс (пункт чек-листа) и внешний (вебхук и ответ расширения); роль «Робот» людям не выдаётся;
//! принтеры кабинета в чек-листе, таблица принтеров и импорт папок из CSV.
//! Замечания ревью: одна группа по двум запросам, отзыв по группе выдачи, нет ответа расширения (срок токена),
//! «Повторить» и «Сбросить шаг», проверки перед выдачей, закрытая заявка, форма настроек не запускает робота,
//! миграция ресурсов «прочее».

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
use std::{borrow::Cow, collections::HashMap, net::SocketAddr, sync::Arc};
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
        req.extensions_mut().insert(ConnectInfo("10.1.1.1:5000".parse::<SocketAddr>().unwrap()));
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

    async fn delete(&mut self, uri: &str) -> (StatusCode, Value) {
        self.send(Method::DELETE, uri, None).await
    }

    async fn login(app: &Router, login: &str) -> Self {
        let mut b = Self { app: app.clone(), cookies: HashMap::new() };
        let (code, _) = b.post("/api/auth/login", json!({"login": login, "password": USER_PASS})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "вход {login}");
        b
    }
}

/// Ответ расширения: без сеанса, только с токеном из вебхука.
async fn callback(app: &Router, token: &str, body: Value) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/api/helpdesk/access/callback")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo("10.1.1.9:5000".parse::<SocketAddr>().unwrap()));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// Пустая тестовая база `<prefix>_<pid>`.
async fn empty_db(prefix: &str) -> Option<PgPool> {
    let Ok(url) = std::env::var("PULT_TEST_DATABASE_URL") else {
        assert!(std::env::var("CI").is_err(), "в CI нужен PULT_TEST_DATABASE_URL");
        eprintln!("PULT_TEST_DATABASE_URL не задан — интеграционный тест пропущен");
        return None;
    };
    let name = format!("{prefix}_{}", std::process::id());
    let mut c = PgConnection::connect(&url).await.expect("подключение");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .execute(&mut c)
        .await
        .expect("удаление старой базы");
    sqlx::query(&format!("CREATE DATABASE {name}")).execute(&mut c).await.expect("создание базы");
    let (base, _) = url.rsplit_once('/').unwrap();
    Some(PgPool::connect(&format!("{base}/{name}")).await.expect("подключение к тестовой базе"))
}

async fn db() -> Option<PgPool> {
    let pool = empty_db("pult_robot").await?;
    sqlx::migrate!("../../migrations").run(&pool).await.expect("миграции");
    Some(pool)
}

/// Версия миграции робота: ресурсы «прочее» переводятся в новые типы.
const ROBOT_MIGRATION: i64 = 20261204000000;

#[tokio::test]
async fn other_resources_keep_access_after_migration() {
    let Some(pool) = empty_db("pult_robot_mig").await else { return };
    // База до миграции робота: старый тип «прочее» — с группой AD и без.
    let mut before = sqlx::migrate!("../../migrations");
    let old: Vec<_> = before.migrations.iter().filter(|m| m.version < ROBOT_MIGRATION).cloned().collect();
    before.migrations = Cow::Owned(old);
    before.run(&pool).await.expect("миграции до робота");
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO persons (last_name, first_name, source) VALUES ('Владельцев', 'Олег', 'manual') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for (name, group) in [("Папка с группой", Some("CN=Docs,OU=Groups,DC=corp,DC=local")), ("Пропуск", None)]
    {
        sqlx::query("INSERT INTO access_resources (kind, name, group_dn, owner_id) VALUES ('other', $1, $2, $3)")
            .bind(name)
            .bind(group)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::migrate!("../../migrations").run(&pool).await.expect("миграция робота на данных");
    let kinds: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT name, kind, group_dn FROM access_resources ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        kinds,
        [
            (
                "Папка с группой".to_string(),
                "share".to_string(),
                Some("CN=Docs,OU=Groups,DC=corp,DC=local".to_string())
            ),
            ("Пропуск".to_string(), "manual".to_string(), None),
        ],
        "с группой — папка (выдаётся той же группой), без группы — ручной"
    );
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap_or_else(|| panic!("нет id: {v}")).to_string()
}

async fn comments(pool: &PgPool, n: i64) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT c.body FROM ticket_comments c JOIN tickets t ON t.id = c.ticket_id WHERE t.number = $1 ORDER BY c.created_at",
    )
    .bind(n)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn bells(pool: &PgPool, person: Uuid, kind: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM notifications WHERE user_id = (SELECT id FROM users WHERE person_id = $1) AND kind = $2",
    )
    .bind(person)
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Состояние запроса глазами сотрудника.
async fn state(b: &mut Browser, n: i64) -> Value {
    let (code, r) = b.get(&format!("/api/helpdesk/tickets/{n}/access")).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    r
}

#[tokio::test]
async fn robot_acceptance() {
    let Some(pool) = db().await else { return };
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

    let dir = Directory::new(vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("boss", "Главбухова", "Анна", 3),
        FakeUser::person("emp", "Сотрудников", "Иван", 4),
        FakeUser::person("emp2", "Другой", "Пётр", 5),
        FakeUser::person("emp3", "Третий", "Семён", 6),
    ]);
    dir.add_group("Бухгалтерия-папка", &[]);
    dir.add_group("PRN-305-HP-LaserJet-M404", &[]);
    let accounting = Directory::group_dn("Бухгалтерия-папка");
    let printer_group = Directory::group_dn("PRN-305-HP-LaserJet-M404");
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
        helpdesk: HelpdeskState { files_dir: std::env::temp_dir().join(format!("pult-robot-{}", std::process::id())) },
    };
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .merge(<CoreModule as Module<St>>::routes(&CoreModule))
        .merge(<PeopleModule as Module<St>>::routes(&PeopleModule))
        .merge(<HelpdeskModule as Module<St>>::routes(&HelpdeskModule))
        .merge(<DirectoryModule as Module<St>>::routes(&DirectoryModule))
        .split_for_parts();
    let app: Router = router.with_state(st.clone());
    // Проход робота и операции каталога — так же, как их вызывает очередь.
    let tick = || {
        let core = st.core.clone();
        async move { pult_helpdesk::robot::tick(&core).await.unwrap() }
    };
    let run_op = |op: Uuid| {
        let core = st.core.clone();
        async move { pult_helpdesk::access::run_operation(&core, op, false).await.unwrap() }
    };
    let ops_of = |req: Uuid| {
        let pool = pool.clone();
        async move {
            let r: (Option<Uuid>, Option<Uuid>) =
                sqlx::query_as("SELECT operation_id, revoke_operation_id FROM access_requests WHERE id = $1")
                    .bind(req)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            r
        }
    };

    let mut admin = Browser::login(&app, "admin").await;
    let (code, s) = admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
    assert_eq!(code, StatusCode::OK, "{s}");
    let mut eng1 = Browser::login(&app, "eng1").await;
    let mut boss = Browser::login(&app, "boss").await;
    let mut emp = Browser::login(&app, "emp").await;
    let mut emp2 = Browser::login(&app, "emp2").await;
    let mut emp3 = Browser::login(&app, "emp3").await;
    let one = |q: &'static str, login: &'static str| {
        let pool = pool.clone();
        async move {
            let id: Uuid = sqlx::query_scalar(q).bind(login).fetch_one(&pool).await.unwrap();
            id
        }
    };
    const USER: &str =
        "SELECT u.id FROM users u JOIN ad_accounts a ON a.id = u.ad_account_id WHERE a.sam_account_name = $1";
    const PERSON: &str =
        "SELECT p.id FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id WHERE a.sam_account_name = $1";
    let u1 = one(USER, "eng1").await;
    let (code, b) = admin.put(&format!("/api/admin/users/{u1}/roles"), json!({"roles": ["engineer"]})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");

    // --- Роль «Робот» — только у робота ---
    let (code, e) = admin.put(&format!("/api/admin/users/{u1}/roles"), json!({"roles": ["engineer", "robot"]})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "роль робота людям не выдаётся: {e}");
    let (_, roles) = admin.get("/api/admin/roles").await;
    let robot_role =
        roles["roles"].as_array().unwrap().iter().find(|r| r["code"] == "robot").cloned().unwrap_or(Value::Null);
    assert!(robot_role.to_string().contains("directory.group.add_member"), "явный список разрешений: {roles}");
    assert!(!robot_role.to_string().contains("directory.user.reset_password"), "{robot_role}");
    let e = sqlx::query("INSERT INTO user_roles (user_id, role_id) SELECT $1, id FROM roles WHERE code = 'robot'")
        .bind(u1)
        .execute(&pool)
        .await;
    assert!(e.is_err(), "и в обход API (триггер базы)");

    let (_, site) =
        admin.post("/api/admin/sites", json!({"name": "Офис А", "timezone": "Europe/Moscow", "is_active": true})).await;
    let site = id(&site);
    let (code, r) = admin.put(&format!("/api/admin/sites/{site}/engineers"), json!({"l1": [u1], "l2": []})).await;
    assert!(code.is_success(), "{r}");
    sqlx::query(
        "UPDATE persons SET site_id = $1::uuid, email = a.mail FROM ad_accounts a WHERE a.id = persons.ad_account_id",
    )
    .bind(&site)
    .execute(&pool)
    .await
    .unwrap();
    let (_, cats) = emp.get("/api/helpdesk/categories").await;
    let access_cat = cats.as_array().unwrap().iter().find(|c| c["name"] == "Запрос доступа").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (code, cfg) = admin
        .put(
            "/api/admin/directory",
            json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS,
                   "user_ous": [format!("OU=Users,{BASE_DN}")], "groups": [accounting, printer_group],
                   "require_ticket": true}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{cfg}");

    // --- Робот выключен по умолчанию; настройки — у directory.manage ---
    let (code, e) = eng1.get("/api/admin/helpdesk/access/robot").await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, r) = admin.get("/api/admin/helpdesk/access/robot").await;
    assert_eq!(code, StatusCode::OK, "{r}");
    assert_eq!((r["settings"]["auto_grant"].as_bool(), r["settings"]["stopped"].as_bool()), (Some(false), Some(false)));
    let robot =
        |auto: bool, stopped: bool, max: u32| json!({"auto_grant": auto, "stopped": stopped, "max_per_hour": max});
    let (code, e) = admin.put("/api/admin/helpdesk/access/robot", robot(true, false, 0)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "лимит от 1: {e}");
    let (code, r) = admin.put("/api/admin/helpdesk/access/robot", robot(true, false, 30)).await;
    assert_eq!((code, r["settings"]["auto_grant"].as_bool()), (StatusCode::OK, Some(true)), "{r}");

    // --- Ресурсы всех типов ---
    let boss_person = one(PERSON, "boss").await;
    let admin_cookies = admin.cookies.clone();
    let resource = |body: Value| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        async move {
            let (code, r) = admin.post("/api/admin/helpdesk/access/resources", body).await;
            assert_eq!(code, StatusCode::CREATED, "{r}");
            id(&r)
        }
    };
    let buh = resource(json!({"kind": "ad_group", "name": "Бухгалтерия — общая папка", "group_dn": accounting,
                              "owner_id": boss_person}))
    .await;
    let printer = resource(json!({"kind": "printer", "name": "Принтер 305", "group_dn": printer_group,
                                  "path": "\\\\print01\\305-HP-LaserJet-M404", "owner_id": boss_person}))
    .await;
    let manual = resource(json!({"kind": "manual", "name": "Пропуск на парковку", "owner_id": boss_person})).await;
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/access/resources",
            json!({"kind": "printer", "name": "Без группы", "owner_id": boss_person}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "принтеру нужна группа: {e}");
    // Внешний ресурс: расширение с вебхуком (как после установки по манифесту).
    let admin_user = one(USER, "admin").await;
    let hook: Uuid = sqlx::query_scalar(
        "INSERT INTO webhooks (name, url, events, secret, is_active, format)
         VALUES ('crm 1.0', 'https://crm.example.com/pult', '{}', $1, true, 'pult') RETURNING id",
    )
    .bind(core.secrets.encrypt(&Secret::new("hook-secret")).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    let ext: Uuid = sqlx::query_scalar(
        "INSERT INTO extensions (ext_id, name, version, manifest, webhook_id, installed_by)
         VALUES ('com.example.crm', 'CRM', '1.0', '{}', $1, $2) RETURNING id",
    )
    .bind(hook)
    .bind(admin_user)
    .fetch_one(&pool)
    .await
    .unwrap();
    let external =
        resource(json!({"kind": "external", "name": "CRM", "extension_id": ext, "owner_id": boss_person})).await;

    // Запрос доступа: заявка сотрудника, отправка владельцу, решение владельца.
    let ask = |b: &mut Browser, res: &str, until: Option<String>| {
        let body = json!({"title": "Нужен доступ", "site_id": site, "category_id": access_cat, "resource_id": res,
                          "access_until": until});
        let mut b = Browser { app: app.clone(), cookies: b.cookies.clone() };
        async move {
            let (code, c) = b.post("/api/helpdesk/tickets", body).await;
            assert_eq!(code, StatusCode::CREATED, "{c}");
            c["number"].as_i64().unwrap()
        }
    };
    let (eng1_cookies, boss_cookies) = (eng1.cookies.clone(), boss.cookies.clone());
    let approve = |n: i64, until: Option<String>| {
        let mut eng1 = Browser { app: app.clone(), cookies: eng1_cookies.clone() };
        let mut boss = Browser { app: app.clone(), cookies: boss_cookies.clone() };
        async move {
            let (code, req) = eng1.post(&format!("/api/helpdesk/tickets/{n}/access/send"), json!({})).await;
            assert_eq!(code, StatusCode::OK, "{req}");
            let (code, req) = boss
                .post(&format!("/api/helpdesk/approvals/{}", id(&req)), json!({"approve": true, "expires_at": until}))
                .await;
            assert_eq!((code, req["status"].as_str()), (StatusCode::OK, Some("approved")), "{req}");
            req
        }
    };
    let fmt = |d: time::OffsetDateTime| d.format(&time::format_description::well_known::Rfc3339).unwrap();
    let now = time::OffsetDateTime::now_utc();

    // --- Временный доступ: срок в прошлом не принимается ---
    let (code, e) = emp
        .post(
            "/api/helpdesk/tickets",
            json!({"title": "x", "site_id": site, "category_id": access_cat, "resource_id": buh,
                   "access_until": fmt(now - time::Duration::hours(1))}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{e}");

    // --- Согласовано → робот выдаёт сам ---
    let emp_person = one(PERSON, "emp").await;
    let n1 = ask(&mut emp, &buh, Some(fmt(now + time::Duration::days(30)))).await;
    let req1 = approve(n1, Some(fmt(now + time::Duration::hours(2)))).await;
    let r1: Uuid = id(&req1).parse().unwrap();
    assert_eq!(req1["delivery"], "grant_queued", "после согласования — шаг у робота: {req1}");
    assert!(req1["expires_at"].is_string(), "владелец задал срок: {req1}");
    assert_eq!(tick().await, 1);
    let r = state(&mut emp, n1).await;
    assert_eq!(r["delivery"], "granting", "{r}");
    let (Some(op), _) = ops_of(r1).await else { panic!("операция робота") };
    assert_eq!(run_op(op).await["status"], "done");
    let r = state(&mut emp, n1).await;
    assert_eq!((r["status"].as_str(), r["delivery"].as_str()), (Some("done"), None), "{r}");
    let emp_dn = FakeUser::person("emp", "Сотрудников", "Иван", 4).dn();
    assert!(dir.members("Бухгалтерия-папка").iter().any(|m| m.eq_ignore_ascii_case(&emp_dn)), "доступ выдан");
    let (_, view) = admin.get(&format!("/api/directory/operations/{op}")).await;
    assert_eq!((view["robot"].as_bool(), view["requested_by_name"].as_str()), (Some(true), Some("Робот")), "{view}");
    let log: Vec<Value> = sqlx::query_scalar(
        "SELECT details FROM audit_log WHERE action = 'directory.group.add_member' ORDER BY id DESC LIMIT 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!((log[0]["robot"].as_bool(), log[0]["ticket"].as_i64()), (Some(true), Some(n1)), "{log:?}");
    let grant_log: Value = sqlx::query_scalar(
        "SELECT details FROM audit_log WHERE action = 'access.robot.grant' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let boss_user = one(USER, "boss").await;
    assert_eq!(
        (grant_log["resource"].as_str(), grant_log["approved_by"].as_str()),
        (Some("Бухгалтерия — общая папка"), Some(boss_user.to_string().as_str())),
        "аудит: робот, ресурс, заявка, кто согласовал: {grant_log}"
    );
    assert!(comments(&pool, n1).await.iter().any(|c| c.contains("выдан до")), "итог — в ленте");
    assert_eq!(bells(&pool, emp_person, "helpdesk.access_granted").await, 1);
    let (_, history) = emp.get(&format!("/api/helpdesk/access/{r1}/history")).await;
    let actions: Vec<&str> = history.as_array().unwrap().iter().filter_map(|e| e["action"].as_str()).collect();
    assert_eq!(actions, ["queued", "grant", "granted"], "{history}");
    let (code, _) = emp2.get(&format!("/api/helpdesk/access/{r1}/history")).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "чужая история не видна");

    // --- За день до срока — уведомление; срок вышел — робот забирает ---
    assert_eq!(tick().await, 0);
    assert_eq!(bells(&pool, emp_person, "helpdesk.access_expiring").await, 1, "сотруднику");
    assert_eq!(bells(&pool, boss_person, "helpdesk.access_expiring").await, 1, "владельцу");
    tick().await;
    assert_eq!(bells(&pool, emp_person, "helpdesk.access_expiring").await, 1, "один раз");
    sqlx::query("UPDATE access_requests SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(r1)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(tick().await, 1, "срок вышел — шаг «забрать»");
    let (_, Some(rop)) = ops_of(r1).await else { panic!("операция отзыва") };
    assert_eq!(run_op(rop).await["status"], "done");
    let r = state(&mut emp, n1).await;
    assert_eq!((r["status"].as_str(), r["revoke_reason"].as_str()), (Some("revoked"), Some("expired")), "{r}");
    assert!(!dir.members("Бухгалтерия-папка").iter().any(|m| m.eq_ignore_ascii_case(&emp_dn)), "доступ забран");
    assert_eq!(bells(&pool, boss_person, "helpdesk.access_revoked").await, 1);

    // --- Принтер: выдал робот, сотрудник забирает сам; «Остановить робота» ---
    let n2 = ask(&mut emp2, &printer, None).await;
    let r2: Uuid = id(&approve(n2, None).await).parse().unwrap();
    tick().await;
    run_op(ops_of(r2).await.0.unwrap()).await;
    let r = state(&mut emp2, n2).await;
    assert_eq!(
        (r["status"].as_str(), r["resource_path"].as_str()),
        (Some("done"), Some("\\\\print01\\305-HP-LaserJet-M404"))
    );
    let (code, _) = emp.post(&format!("/api/helpdesk/access/{r2}/revoke"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "чужой доступ сотрудник не забирает");
    let (code, e) = eng1.post("/api/admin/helpdesk/access/robot/stop", json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, r) = admin.post("/api/admin/helpdesk/access/robot/stop", json!({})).await;
    assert_eq!((code, r["settings"]["stopped"].as_bool()), (StatusCode::OK, Some(true)), "{r}");
    let (code, r) =
        emp2.post(&format!("/api/helpdesk/access/{r2}/revoke"), json!({"comment": "Перешёл в другой отдел"})).await;
    assert_eq!((code, r["delivery"].as_str()), (StatusCode::OK, Some("revoke_queued")), "{r}");
    let (code, _) = emp2.post(&format!("/api/helpdesk/access/{r2}/revoke"), json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "уже забирается");
    assert_eq!(tick().await, 0, "робот остановлен — очередь стоит");
    assert_eq!(state(&mut emp2, n2).await["delivery"], "revoke_queued");
    // Сохранение формы настроек «остановлен» не меняет: запуск — отдельное действие.
    let (code, r) = admin.put("/api/admin/helpdesk/access/robot", robot(true, false, 30)).await;
    assert_eq!((code, r["settings"]["stopped"].as_bool()), (StatusCode::OK, Some(true)), "{r}");
    assert_eq!(tick().await, 0, "форма не запускает робота");
    let (code, e) = eng1.post("/api/admin/helpdesk/access/robot/start", json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, r) = admin.post("/api/admin/helpdesk/access/robot/start", json!({})).await;
    assert_eq!(
        (code, r["settings"]["stopped"].as_bool(), r["queued"].as_i64()),
        (StatusCode::OK, Some(false), Some(1)),
        "{r}"
    );
    let (code, r) = admin.post("/api/admin/helpdesk/access/robot/stop", json!({})).await;
    assert_eq!(r["settings"]["stopped"].as_bool(), Some(true), "{code} {r}");
    admin.put("/api/admin/helpdesk/access/robot", robot(true, false, 30)).await;
    admin.post("/api/admin/helpdesk/access/robot/start", json!({})).await;
    assert_eq!(tick().await, 1);
    run_op(ops_of(r2).await.1.unwrap()).await;
    let r = state(&mut emp2, n2).await;
    assert_eq!((r["status"].as_str(), r["revoke_reason"].as_str()), (Some("revoked"), Some("employee")), "{r}");

    // --- Лимит в час ---
    let used: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM access_events WHERE robot AND action IN ('grant', 'revoke') AND created_at > now() - interval '1 hour'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(used, 4);
    let (code, _) = admin.put("/api/admin/helpdesk/access/robot", robot(true, false, used as u32)).await;
    assert_eq!(code, StatusCode::OK);
    let n3 = ask(&mut emp3, &buh, None).await;
    let r3: Uuid = id(&approve(n3, None).await).parse().unwrap();
    assert_eq!(tick().await, 0, "лимит исчерпан");
    assert_eq!(state(&mut emp3, n3).await["delivery"], "grant_queued");

    // --- Робот без разрешения получает отказ (та же проверка прав, что у людей) ---
    let (code, b) = admin
        .put("/api/admin/roles/robot/permissions", json!({"permissions": ["directory.group.remove_member"]}))
        .await;
    assert!(code.is_success(), "{b}");
    admin.put("/api/admin/helpdesk/access/robot", robot(true, false, 30)).await;
    assert_eq!(tick().await, 1);
    let r = state(&mut emp3, n3).await;
    assert_eq!((r["status"].as_str(), r["delivery"].as_str()), (Some("approved"), None), "{r}");
    assert!(r["error"].as_str().is_some_and(|e| e.contains("инженер разбирается")), "заявителю — без текста AD: {r}");
    let r = state(&mut eng1, n3).await;
    assert!(r["error"].as_str().is_some_and(|e| e.contains("нет права")), "инженеру — полный текст: {r}");
    assert_eq!(ops_of(r3).await.0, None, "операция не создана");
    let (code, b) = admin
        .put(
            "/api/admin/roles/robot/permissions",
            json!({"permissions": ["directory.group.add_member", "directory.group.remove_member"]}),
        )
        .await;
    assert!(code.is_success(), "{b}");
    // «Повторить»: инженер (сотрудник — нет).
    let (code, e) = emp3.post(&format!("/api/helpdesk/access/{r3}/grant"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, e) = emp3.post(&format!("/api/helpdesk/access/{r3}/retry"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, r) = eng1.post(&format!("/api/helpdesk/access/{r3}/retry"), json!({})).await;
    assert_eq!((code, r["delivery"].as_str()), (StatusCode::OK, Some("grant_queued")), "{r}");
    let (code, e) = eng1.post(&format!("/api/helpdesk/access/{r3}/retry"), json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "шаг уже в очереди: {e}");
    tick().await;
    run_op(ops_of(r3).await.0.unwrap()).await;
    assert_eq!(state(&mut emp3, n3).await["status"], "done");
    // Владелец ресурса видит выданное и забирает.
    let (_, owned) = boss.get("/api/helpdesk/access/owned").await;
    assert!(owned.as_array().unwrap().iter().any(|o| o["id"] == r3.to_string() && o["status"] == "done"), "{owned}");
    let (code, r) = boss.post(&format!("/api/helpdesk/access/{r3}/revoke"), json!({})).await;
    assert_eq!((code, r["delivery"].as_str()), (StatusCode::OK, Some("revoke_queued")), "{r}");
    tick().await;
    run_op(ops_of(r3).await.1.unwrap()).await;
    let r = state(&mut emp3, n3).await;
    assert_eq!((r["status"].as_str(), r["revoke_reason"].as_str()), (Some("revoked"), Some("owner")), "{r}");

    // --- Ручной ресурс: пункт чек-листа ---
    let n4 = ask(&mut emp, &manual, None).await;
    let r4: Uuid = id(&approve(n4, None).await).parse().unwrap();
    tick().await;
    let item: (Uuid, String) = sqlx::query_as(
        "SELECT i.id, i.title FROM ticket_checklist_items i JOIN access_requests q ON q.item_id = i.id WHERE q.id = $1",
    )
    .bind(r4)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(item.1.contains("Выдать доступ к «Пропуск на парковку»"), "{}", item.1);
    let (code, e) = eng1.delete(&format!("/api/helpdesk/tickets/{n4}/checklist/{}", item.0)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "шаг выдачи не удалить: {e}");
    let (code, e) = eng1.put(&format!("/api/helpdesk/tickets/{n4}/checklist/{}", item.0), json!({"done": true})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{e}");
    assert_eq!(state(&mut emp, n4).await["status"], "done");
    emp.post(&format!("/api/helpdesk/access/{r4}/revoke"), json!({})).await;
    tick().await;
    let item: (Uuid, String) = sqlx::query_as(
        "SELECT i.id, i.title FROM ticket_checklist_items i JOIN access_requests q ON q.item_id = i.id WHERE q.id = $1",
    )
    .bind(r4)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(item.1.contains("Забрать доступ"), "{}", item.1);
    eng1.put(&format!("/api/helpdesk/tickets/{n4}/checklist/{}", item.0), json!({"done": true})).await;
    assert_eq!(state(&mut emp, n4).await["status"], "revoked");

    // --- Внешний ресурс: вебхук расширению и его ответ ---
    let n5 = ask(&mut emp, &external, None).await;
    let r5: Uuid = id(&approve(n5, None).await).parse().unwrap();
    tick().await;
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = 'helpdesk.access_webhook'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(jobs, 1, "вебхук поставлен");
    assert_eq!(state(&mut emp, n5).await["delivery"], "granting");
    let (code, _) = callback(&app, "pult_acc_wrong", json!({"ok": true})).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    let secret: Vec<u8> = sqlx::query_scalar("SELECT callback_secret FROM access_requests WHERE id = $1")
        .bind(r5)
        .fetch_one(&pool)
        .await
        .unwrap();
    let token = core.secrets.decrypt(&secret).unwrap().expose().to_string();
    let (code, r) = callback(&app, &token, json!({"ok": true, "message": "Учётка в CRM создана"})).await;
    assert_eq!((code, r["status"].as_str()), (StatusCode::OK, Some("done")), "{r}");
    let (code, _) = callback(&app, &token, json!({"ok": true})).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED, "токен одноразовый");

    // --- Расширение не ответило за 72 часа: ответ после срока — 410, шаг — с ошибкой ---
    let (code, r) = emp.post(&format!("/api/helpdesk/access/{r5}/revoke"), json!({})).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    assert_eq!(tick().await, 1);
    assert_eq!(state(&mut emp, n5).await["delivery"], "revoking");
    let ttl: bool = sqlx::query_scalar(
        "SELECT callback_expires_at BETWEEN now() + interval '71 hours' AND now() + interval '73 hours'
           FROM access_requests WHERE id = $1",
    )
    .bind(r5)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(ttl, "токен ответа — на 72 часа");
    let secret: Vec<u8> = sqlx::query_scalar(
        "UPDATE access_requests SET callback_expires_at = now() - interval '1 minute' WHERE id = $1 RETURNING callback_secret",
    )
    .bind(r5)
    .fetch_one(&pool)
    .await
    .unwrap();
    let token = core.secrets.decrypt(&secret).unwrap().expose().to_string();
    let (code, _) = callback(&app, &token, json!({"ok": true})).await;
    assert_eq!(code, StatusCode::GONE, "ответ после срока не принимается");
    tick().await;
    let r = state(&mut eng1, n5).await;
    assert_eq!((r["status"].as_str(), r["delivery"].as_str()), (Some("done"), None), "{r}");
    assert!(r["error"].as_str().is_some_and(|e| e.contains("не ответило за 72 часа")), "{r}");
    // Не удалось забрать — знают владелец ресурса и администраторы ресурсов, не только исполнитель.
    let admin_person = one(PERSON, "admin").await;
    assert_eq!(bells(&pool, boss_person, "helpdesk.access_failed").await, 1, "владельцу");
    assert_eq!(bells(&pool, admin_person, "helpdesk.access_failed").await, 1, "администратору ресурсов");
    let (_, h) = emp.get(&format!("/api/helpdesk/access/{r5}/history")).await;
    let failed = h.as_array().unwrap().iter().find(|e| e["action"] == "failed").unwrap();
    assert!(failed["details"]["message"].as_str().is_some_and(|m| m.contains("инженер разбирается")), "{h}");
    // «Повторить»: владелец ресурса может, сотрудник — нет.
    let (code, _) = emp.post(&format!("/api/helpdesk/access/{r5}/retry"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, r) = boss.post(&format!("/api/helpdesk/access/{r5}/retry"), json!({})).await;
    assert_eq!((code, r["delivery"].as_str()), (StatusCode::OK, Some("revoke_queued")), "{r}");
    tick().await;
    assert_eq!(state(&mut emp, n5).await["delivery"], "revoking");
    // «Сбросить шаг» — администратор ресурсов.
    let (code, _) = eng1.post(&format!("/api/helpdesk/access/{r5}/reset"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, r) = admin.post(&format!("/api/helpdesk/access/{r5}/reset"), json!({})).await;
    assert_eq!((code, r["delivery"].as_str(), r["status"].as_str()), (StatusCode::OK, None, Some("done")), "{r}");
    assert!(r["error"].as_str().is_some_and(|e| e.contains("сброшен")), "{r}");
    let (code, _) = admin.post(&format!("/api/helpdesk/access/{r5}/reset"), json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "сбрасывать нечего");

    // --- Принтеры кабинета: пункт чек-листа и таблица П0 ---
    sqlx::query(
        "INSERT INTO assets (type_id, name, site_id, room, attributes)
         SELECT id, 'Принтер 305', $1::uuid, '305', '{\"model\": \"HP LaserJet M404\", \"ip\": \"10.0.0.21\"}'
           FROM asset_types WHERE code = 'printer'",
    )
    .bind(&site)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE persons SET room = '305' WHERE id = $1").bind(emp_person).execute(&pool).await.unwrap();
    let (code, e) = eng1
        .post(
            &format!("/api/helpdesk/tickets/{n5}/checklist"),
            json!({"items": [{"title": "Подключить принтеры кабинета", "action": "printers.room"}]}),
        )
        .await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{e}");
    let title: String = sqlx::query_scalar(
        "SELECT title FROM ticket_checklist_items WHERE action = 'printers.room' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(title, "Подключить принтеры кабинета 305: HP LaserJet M404 (10.0.0.21)");
    let in_template: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ticket_templates WHERE name = 'Новый сотрудник' AND checklist @> '[{\"action\": \"printers.room\"}]')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(in_template, "пункт — в шаблоне «Новый сотрудник»");
    let (code, t) = eng1.get("/api/admin/helpdesk/printers?check=true").await;
    assert_eq!(code, StatusCode::OK, "{t}");
    let row = &t["rows"][0];
    assert_eq!(
        (row["proposed_queue"].as_str(), row["proposed_group"].as_str(), row["ad"].as_str()),
        (Some("305-HP-LaserJet-M404"), Some("PRN-305-HP-LaserJet-M404"), Some("found")),
        "{t}"
    );
    assert_eq!(row["found_dn"].as_str().map(str::to_lowercase), Some(printer_group.to_lowercase()));
    let (code, _) = emp.get("/api/admin/helpdesk/printers").await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // --- Импорт папок из CSV: предпросмотр, затем создание ---
    let csv = "Название;Путь;Группа\nСклад;\\\\fs01\\sklad;CORP\\Бухгалтерия-папка\nАрхив;\\\\fs01\\arch;Нет-такой\n\
               Бухгалтерия — общая папка;\\\\fs01\\buh;Бухгалтерия-папка\n";
    let (code, p) = admin.post("/api/admin/helpdesk/access/import", json!({"csv": csv, "owner_id": boss_person})).await;
    assert_eq!(code, StatusCode::OK, "{p}");
    let st: Vec<&str> = p["rows"].as_array().unwrap().iter().filter_map(|r| r["status"].as_str()).collect();
    assert_eq!(st, ["new", "group_not_found", "exists"], "{p}");
    assert_eq!(p["rows"][0]["group_dn"].as_str().map(str::to_lowercase), Some(accounting.to_lowercase()));
    assert_eq!(p["created"], 0, "предпросмотр ничего не создаёт");
    let (code, p) = admin
        .post("/api/admin/helpdesk/access/import", json!({"csv": csv, "owner_id": boss_person, "dry_run": false}))
        .await;
    assert_eq!((code, p["created"].as_i64()), (StatusCode::OK, Some(1)), "{p}");
    let (_, list) = admin.get("/api/admin/helpdesk/access/resources").await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "Склад" && r["kind"] == "share" && r["path"] == "\\\\fs01\\sklad"),
        "{list}"
    );

    // --- Одна группа по двум запросам: отзыв одного не убирает из группы; отзыв — из группы выдачи ---
    let scans = json!({"kind": "share", "name": "Сканы принтера 305", "group_dn": printer_group,
                       "path": "\\\\fs01\\scan305", "owner_id": boss_person});
    let scans_id = resource(scans.clone()).await;
    let n6 = ask(&mut emp, &printer, None).await;
    let r6: Uuid = id(&approve(n6, None).await).parse().unwrap();
    let n7 = ask(&mut emp, &scans_id, None).await;
    let r7: Uuid = id(&approve(n7, None).await).parse().unwrap();
    assert_eq!(tick().await, 2);
    run_op(ops_of(r6).await.0.unwrap()).await;
    run_op(ops_of(r7).await.0.unwrap()).await;
    assert_eq!(
        (state(&mut emp, n6).await["status"].clone(), state(&mut emp, n7).await["status"].clone()),
        ("done".into(), "done".into())
    );
    let in_printer = || dir.members("PRN-305-HP-LaserJet-M404").iter().any(|m| m.eq_ignore_ascii_case(&emp_dn));
    assert!(in_printer());
    // Ресурс перевели на другую группу — выданное раньше отзывается из прежней.
    let mut moved = scans.clone();
    moved["group_dn"] = json!(accounting);
    let (code, r) = admin.put(&format!("/api/admin/helpdesk/access/resources/{scans_id}"), moved).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    let (code, _) = emp.post(&format!("/api/helpdesk/access/{r6}/revoke"), json!({})).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(tick().await, 1);
    assert_eq!(state(&mut emp, n6).await["status"], "revoked");
    assert_eq!(ops_of(r6).await.1, None, "AD не трогали");
    assert!(in_printer(), "группа остаётся по другому запросу");
    assert!(comments(&pool, n6).await.iter().any(|c| c.contains(&format!("остаётся по заявке #{n7}"))));
    let kept: Option<i64> = sqlx::query_scalar(
        "SELECT (details->>'kept')::bigint FROM access_events WHERE request_id = $1 AND action = 'revoked'",
    )
    .bind(r6)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(kept, Some(n7));
    emp.post(&format!("/api/helpdesk/access/{r7}/revoke"), json!({})).await;
    assert_eq!(tick().await, 1);
    let v = run_op(ops_of(r7).await.1.unwrap()).await;
    assert_eq!(
        v["group_dn"].as_str().map(str::to_lowercase),
        Some(printer_group.to_lowercase()),
        "из группы, через которую выдано: {v}"
    );
    assert!(!in_printer(), "последний запрос — из группы убран");
    assert!(dir.members("Бухгалтерия-папка").iter().all(|m| !m.eq_ignore_ascii_case(&emp_dn)));

    // --- Инвентаризация ПК сотрудника: принтер подключён, ярлык на папку, сверка с сервером печати ---
    let r = state(&mut emp, n6).await;
    assert!(r["printer_connected"].is_null(), "ПК с агентом нет — нет данных: {r}");
    let (_, rp) = eng1.get(&format!("/api/helpdesk/tickets/{n5}/room-printers")).await;
    assert_eq!((rp["room"].as_str(), rp["printers"][0]["on_pc"].is_null()), (Some("305"), true), "{rp}");
    let device = |host: &str, printers: Option<Value>, links: Option<Value>| {
        let pool = pool.clone();
        let host = host.to_string();
        async move {
            let d: Uuid = sqlx::query_scalar("INSERT INTO devices (hostname) VALUES ($1) RETURNING id")
                .bind(&host)
                .fetch_one(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO device_inventory (device_id, printers, network_links) VALUES ($1, $2, $3)")
                .bind(d)
                .bind(printers)
                .bind(links)
                .execute(&pool)
                .await
                .unwrap();
            d
        }
    };
    // Старый агент: инвентаризация есть, принтеров и ярлыков в ней нет — по-прежнему «нет данных».
    let ws_old = device("WS-OLD", None, None).await;
    let session = |d: Uuid, login: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO device_sessions (device_id, session_id, account_id, username, state)
                 SELECT $1, 2, id, sam_account_name, 'active' FROM ad_accounts WHERE sam_account_name = $2",
            )
            .bind(d)
            .bind(login)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    session(ws_old, "emp").await;
    assert!(state(&mut emp, n6).await["printer_connected"].is_null());
    let ws = device(
        "WS-EMP",
        Some(json!([
            {"name": "\\\\PRINT01.pult.test\\305-hp-laserjet-m404", "network": true, "user": "emp2"},
            {"name": "Microsoft Print to PDF", "port": "PORTPROMPT:"}
        ])),
        Some(json!([{"kind": "shortcut", "name": "Сканы", "target": "\\\\fs01\\Scan305\\2026", "user": "emp"}])),
    )
    .await;
    session(ws, "emp").await;
    let r = state(&mut emp, n6).await;
    assert_eq!(r["printer_connected"], false, "очередь подключена другим пользователем этого ПК: {r}");
    assert!(r["shortcut_present"].is_null(), "у принтера ярлыка не бывает");
    let r = state(&mut emp, n7).await;
    assert_eq!(r["shortcut_present"], true, "ярлык на папку внутри ресурса: {r}");
    sqlx::query(
        "UPDATE device_inventory SET printers = jsonb_set(printers, '{0,user}', '\"emp\"') WHERE device_id = $1",
    )
    .bind(ws)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(state(&mut emp, n6).await["printer_connected"], true, "очередь ресурса, сервер без домена");
    let (_, mine) = emp.get("/api/helpdesk/access/mine").await;
    let row = mine.as_array().unwrap().iter().find(|v| v["ticket_number"] == n6).cloned().unwrap_or_default();
    assert_eq!(row["printer_connected"], true, "и в «Моих доступах»: {mine}");
    // Пункт «Подключить принтеры кабинета»: принтер 305 — по IP из «Оборудования».
    let (_, rp) = eng1.get(&format!("/api/helpdesk/tickets/{n5}/room-printers")).await;
    assert_eq!(rp["printers"][0]["on_pc"], false, "{rp}");
    sqlx::query(
        "UPDATE device_inventory SET printers = printers || '[{\"name\": \"HP 305\", \"port\": \"IP_10.0.0.21\"}]'
          WHERE device_id = $1",
    )
    .bind(ws)
    .execute(&pool)
    .await
    .unwrap();
    let (_, rp) = eng1.get(&format!("/api/helpdesk/tickets/{n5}/room-printers")).await;
    assert_eq!(rp["printers"][0]["on_pc"], true, "{rp}");
    let (code, _) = emp.get(&format!("/api/helpdesk/tickets/{n5}/room-printers")).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "только инженеру");
    // Сверка П0: сервер печати — ПК с общими очередями.
    let (_, t) = eng1.get("/api/admin/helpdesk/printers").await;
    assert!(t["servers"].as_array().unwrap().is_empty() && t["rows"][0]["server"].is_null(), "{t}");
    device(
        "PRINT01",
        Some(json!([
            {"name": "305-HP-LaserJet-M404", "port": "IP_10.0.0.99", "ip": "10.0.0.99", "shared": true,
             "share_name": "305-HP-LaserJet-M404"},
            {"name": "Бухгалтерия МФУ", "shared": true, "share_name": "Buh-MFU", "ip": "10.0.0.50"},
            {"name": "Локальный", "shared": false}
        ])),
        Some(json!([])),
    )
    .await;
    let (code, t) = eng1.get("/api/admin/helpdesk/printers?check=true").await;
    assert_eq!(code, StatusCode::OK, "{t}");
    assert_eq!(t["servers"], json!(["PRINT01"]), "{t}");
    let row = &t["rows"][0];
    assert_eq!(
        (row["server"].as_str(), row["server_ip"].as_str(), row["server_queue"].as_str()),
        (Some("ip_mismatch"), Some("10.0.0.99"), Some("\\\\PRINT01\\305-HP-LaserJet-M404")),
        "IP порта очереди не тот, что в «Оборудовании»: {t}"
    );
    let orphans = t["orphan_queues"].as_array().unwrap();
    assert_eq!(orphans.len(), 1, "{t}");
    assert_eq!(
        (orphans[0]["queue"].as_str(), orphans[0]["group"].as_str(), orphans[0]["ad"].as_str()),
        (Some("Buh-MFU"), Some("PRN-Buh-MFU"), Some("absent")),
        "очередь без принтера в «Оборудовании», группы нет: {t}"
    );

    // --- Перед выдачей: заявка открыта, ресурс включён ---
    let n8 = ask(&mut emp2, &buh, None).await;
    let r8: Uuid = id(&approve(n8, None).await).parse().unwrap();
    sqlx::query("UPDATE tickets SET status = 'closed' WHERE number = $1").bind(n8).execute(&pool).await.unwrap();
    assert_eq!(tick().await, 1);
    let why = |req: Uuid| {
        let pool = pool.clone();
        async move {
            let r: (String, Option<String>, Option<Uuid>) =
                sqlx::query_as("SELECT status, error, operation_id FROM access_requests WHERE id = $1")
                    .bind(req)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            r
        }
    };
    let (status, error, op) = why(r8).await;
    assert_eq!((status.as_str(), op), ("approved", None));
    assert!(error.is_some_and(|e| e.contains("заявка закрыта")));
    let spare =
        resource(json!({"kind": "ad_group", "name": "Резерв", "group_dn": accounting, "owner_id": boss_person})).await;
    let n9 = ask(&mut emp2, &spare, None).await;
    let r9: Uuid = id(&approve(n9, None).await).parse().unwrap();
    sqlx::query("UPDATE access_resources SET is_active = false WHERE id = $1::uuid")
        .bind(&spare)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(tick().await, 1);
    let (status, error, op) = why(r9).await;
    assert_eq!((status.as_str(), op), ("approved", None));
    assert!(error.is_some_and(|e| e.contains("ресурс выключен")));

    // --- Ручной ресурс в закрытой заявке: робот не переоткрывает; «Сбросить шаг» убирает пункт ---
    let item_of = |req: Uuid| {
        let pool = pool.clone();
        async move {
            let id: Uuid = sqlx::query_scalar("SELECT item_id FROM access_requests WHERE id = $1")
                .bind(req)
                .fetch_one(&pool)
                .await
                .unwrap();
            id
        }
    };
    let n10 = ask(&mut emp2, &manual, None).await;
    let r10: Uuid = id(&approve(n10, None).await).parse().unwrap();
    tick().await;
    let item = item_of(r10).await;
    let (code, e) = eng1.put(&format!("/api/helpdesk/tickets/{n10}/checklist/{item}"), json!({"done": true})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{e}");
    sqlx::query("UPDATE tickets SET status = 'closed' WHERE number = $1").bind(n10).execute(&pool).await.unwrap();
    let (code, _) = emp2.post(&format!("/api/helpdesk/access/{r10}/revoke"), json!({})).await;
    assert_eq!(code, StatusCode::OK);
    tick().await;
    let item = item_of(r10).await;
    let ticket_status = |n: i64| {
        let pool = pool.clone();
        async move {
            let s: String = sqlx::query_scalar("SELECT status FROM tickets WHERE number = $1")
                .bind(n)
                .fetch_one(&pool)
                .await
                .unwrap();
            s
        }
    };
    assert_eq!(ticket_status(n10).await, "closed", "робот не переоткрывает заявку");
    let (code, r) = admin.post(&format!("/api/helpdesk/access/{r10}/reset"), json!({})).await;
    assert_eq!((code, r["delivery"].as_str()), (StatusCode::OK, None), "{r}");
    let left: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM ticket_checklist_items WHERE id = $1)")
        .bind(item)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!left, "пункт сброшенного шага удалён");
    let (code, r) = eng1.post(&format!("/api/helpdesk/access/{r10}/retry"), json!({})).await;
    assert_eq!((code, r["delivery"].as_str()), (StatusCode::OK, Some("revoke_queued")), "{r}");
    tick().await;
    let item = item_of(r10).await;
    let (code, e) =
        eng1.put(&format!("/api/helpdesk/tickets/{n10}/checklist/{item}"), json!({"done": true, "title": "x"})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "в закрытой заявке пункт только отмечают: {e}");
    let (code, e) = eng1.put(&format!("/api/helpdesk/tickets/{n10}/checklist/{item}"), json!({"done": true})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "шаг доступа отмечают и в закрытой заявке: {e}");
    assert_eq!(state(&mut emp2, n10).await["status"], "revoked");
    assert_eq!(ticket_status(n10).await, "closed");
}
