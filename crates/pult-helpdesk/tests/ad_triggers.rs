//! Триггеры по событиям AD и сверка доступа, этап Р4 (ADR-0008), на настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.
//!
//! Триггеры: выключены по умолчанию; первое включение — точка отсчёта без заявок; один факт — одна заявка (повтор
//! синхронизации, перезапуск, параллельный запуск); без согласования ничего не меняется и не забирается; служебная
//! и привилегированная учётки, отключённое самим Pult — не события; неполная синхронизация не разбирается; больше
//! предела — одно предупреждение; «не входили» — с поправкой на задержку и без новых учёток. Факт исчез — ничего
//! не меняется.
//! Сверка: выданное через Pult — не расхождение, вложенные группы названы, уведомление владельцу — только при
//! изменении набора, сбой чтения — «не проверено»; чужие ресурсы владельцу не видны.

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
use pult_helpdesk::{HelpdeskState, api::HelpdeskModule, reconcile, triggers};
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

    async fn approve(&mut self, n: i64) {
        let step = self.run(n).await["steps"][0]["id"].as_str().unwrap().to_string();
        let (code, b) =
            self.post(&format!("/api/helpdesk/scenario-steps/{step}/decide"), json!({"approve": true})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
}

/// Очередь задач — так же, как её разбирает сервер (кроме самих триггеров: их тест запускает сам).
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

/// FILETIME «`days` дней назад».
fn ago(days: i64) -> u64 {
    let t = time::OffsetDateTime::now_utc().unix_timestamp() - days * 86_400;
    u64::try_from(t + 11_644_473_600).unwrap() * 10_000_000
}

/// Стенд: домен, портал, вход администратора.
struct Env {
    core: Core,
    app: Router,
    dir: Directory,
    admin: Browser,
    _dc: FakeDc,
}

/// Своя пустая база теста.
async fn database(suffix: &str) -> Option<PgPool> {
    let Ok(url) = std::env::var("PULT_TEST_DATABASE_URL") else {
        assert!(std::env::var("CI").is_err(), "в CI нужен PULT_TEST_DATABASE_URL");
        eprintln!("PULT_TEST_DATABASE_URL не задан — интеграционный тест пропущен");
        return None;
    };
    let name = format!("pult_triggers{suffix}_{}", std::process::id());
    let mut c = PgConnection::connect(&url).await.expect("подключение");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).execute(&mut c).await.expect("удаление");
    sqlx::query(&format!("CREATE DATABASE {name}")).execute(&mut c).await.expect("создание базы");
    let (base, _) = url.rsplit_once('/').unwrap();
    Some(PgPool::connect(&format!("{base}/{name}")).await.expect("подключение к тестовой базе"))
}

async fn env(suffix: &str, users: Vec<FakeUser>, groups: impl FnOnce(&Directory)) -> Option<Env> {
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
    // Все входили только что: «не входили» проверяется отдельно.
    let users = users.into_iter().map(|u| FakeUser { last_logon: ago(0), ..u }).collect();
    let dir = Directory::new(users);
    groups(&dir);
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
        helpdesk: HelpdeskState {
            files_dir: std::env::temp_dir().join(format!("pult-triggers{suffix}-{}", std::process::id())),
        },
    };
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .merge(<CoreModule as Module<St>>::routes(&CoreModule))
        .merge(<PeopleModule as Module<St>>::routes(&PeopleModule))
        .merge(<HelpdeskModule as Module<St>>::routes(&HelpdeskModule))
        .merge(<DirectoryModule as Module<St>>::routes(&DirectoryModule))
        .split_for_parts();
    let app: Router = router.with_state(st);
    let admin = Browser::login(&app, "admin").await;
    let mut e = Env { core, app, dir, admin, _dc: dc };
    e.sync().await;
    Some(e)
}

impl Env {
    async fn sync(&mut self) {
        let (code, s) = self.admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
        assert_eq!(code, StatusCode::OK, "{s}");
    }

    /// Синхронизация и разбор событий. Ответ — сколько новых.
    async fn pass(&mut self) -> usize {
        self.sync().await;
        triggers::tick(&self.core).await.unwrap()
    }

    async fn scalar(&self, sql: &'static str, arg: &str) -> i64 {
        sqlx::query_scalar(sql).bind(arg).fetch_one(&self.core.db).await.unwrap()
    }

    /// Заявок триггеров про учётку.
    async fn tickets(&self, login: &str) -> i64 {
        self.scalar("SELECT count(*) FROM tickets WHERE title LIKE 'AD: учётка ' || $1 || ' %'", login).await
    }

    async fn ticket(&self, login: &str) -> i64 {
        self.scalar("SELECT max(number) FROM tickets WHERE title LIKE 'AD: учётка ' || $1 || ' %'", login).await
    }

    /// Состояние последнего события учётки.
    async fn event(&self, login: &str) -> Option<(String, String)> {
        sqlx::query_as(
            "SELECT e.kind, e.status FROM ad_trigger_events e JOIN ad_accounts a ON a.id = e.account_id
              WHERE a.sam_account_name = $1 ORDER BY e.detected_at DESC, e.id DESC LIMIT 1",
        )
        .bind(login)
        .fetch_optional(&self.core.db)
        .await
        .unwrap()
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

    async fn resource(&mut self, name: &str, group: &str, owner: &str) -> Uuid {
        let body = json!({"kind": "share", "name": name, "group_dn": Directory::group_dn(group),
                          "owner_id": self.person(owner).await});
        let (code, r) = self.admin.post("/api/admin/helpdesk/access/resources", body).await;
        assert_eq!(code, StatusCode::CREATED, "{r}");
        r["id"].as_str().unwrap().parse().unwrap()
    }

    /// Доступ, выданный через Pult (участник группы уже есть в AD).
    async fn granted(&self, resource: Uuid, login: &str) {
        sqlx::query(
            "WITH t AS (INSERT INTO tickets (kind, title, status) VALUES ('request', 'Доступ', 'closed') RETURNING id)
             INSERT INTO access_requests (ticket_id, resource_id, person_id, status, granted_at, granted_kind, granted_group_dn)
             SELECT t.id, r.id, $2, 'done', now(), r.kind, r.group_dn FROM t, access_resources r WHERE r.id = $1",
        )
        .bind(resource)
        .bind(self.person(login).await)
        .execute(&self.core.db)
        .await
        .unwrap();
    }

    /// Инженер: вошёл и получил роль.
    async fn engineer(&mut self, login: &str) -> Browser {
        let b = Browser::login(&self.app, login).await;
        let id: Uuid = sqlx::query_scalar(
            "SELECT u.id FROM users u JOIN ad_accounts a ON a.id = u.ad_account_id WHERE a.sam_account_name = $1",
        )
        .bind(login)
        .fetch_one(&self.core.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO role_permissions (role_id, permission) SELECT id, 'directory.user.offboard' FROM roles
              WHERE code = 'engineer' ON CONFLICT DO NOTHING",
        )
        .execute(&self.core.db)
        .await
        .unwrap();
        let (code, r) = self.admin.put(&format!("/api/admin/users/{id}/roles"), json!({"roles": ["engineer"]})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{r}");
        b
    }

    /// Запись в AD: учётка записи, область и права робота.
    async fn writer(&mut self, groups: &[&str], archive_ou: &str) {
        sqlx::query(
            "INSERT INTO role_permissions (role_id, permission) SELECT r.id, p FROM roles r,
                    unnest('{directory.group.remove_member,directory.user.enable}'::text[]) p
              WHERE r.code = 'robot' ON CONFLICT DO NOTHING",
        )
        .execute(&self.core.db)
        .await
        .unwrap();
        let groups: Vec<String> = groups.iter().map(|g| Directory::group_dn(g)).collect();
        let body = json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS, "groups": groups,
                          "user_ous": [format!("OU=Users,{BASE_DN}")], "attributes": [], "create_ous": [],
                          "archive_ou": archive_ou, "require_ticket": false});
        let (code, b) = self.admin.put("/api/admin/directory", body).await;
        assert_eq!(code, StatusCode::OK, "{b}");
    }

    /// Сценарий поставки, сохранённый и включённый администратором.
    async fn shipped(&mut self, code: &str) -> Value {
        let (_, list) = self.admin.get("/api/admin/helpdesk/scenarios").await;
        let s = list.as_array().unwrap().iter().find(|s| s["code"] == code).unwrap().clone();
        let uri = format!("/api/admin/helpdesk/scenarios/{}", s["id"].as_str().unwrap());
        let body = json!({"name": s["name"], "description": s["description"], "category_id": s["category_id"],
                          "is_active": true, "steps": s["steps"]});
        let (status, b) = self.admin.put(&uri, body).await;
        assert_eq!(status, StatusCode::OK, "{b}");
        s
    }

    /// Последний вход `days` дней назад (Pult помнит самый поздний — забыть его).
    async fn logon(&self, login: &str, days: i64) {
        self.dir.set_user(login, |u| u.last_logon = ago(days));
        sqlx::query("UPDATE ad_accounts SET last_logon = NULL WHERE sam_account_name = $1")
            .bind(login)
            .execute(&self.core.db)
            .await
            .unwrap();
    }

    /// Лента заявки одной строкой.
    async fn feed(&self, ticket: i64) -> String {
        sqlx::query_scalar(
            "SELECT coalesce(string_agg(c.body, E'\n' ORDER BY c.created_at), '') FROM ticket_comments c
               JOIN tickets t ON t.id = c.ticket_id WHERE t.number = $1",
        )
        .bind(ticket)
        .fetch_one(&self.core.db)
        .await
        .unwrap()
    }

    async fn unread(&self, login: &str, kind: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM notifications n JOIN users u ON u.id = n.user_id
               JOIN ad_accounts a ON a.id = u.ad_account_id WHERE a.sam_account_name = $1 AND n.kind = $2",
        )
        .bind(login)
        .bind(kind)
        .fetch_one(&self.core.db)
        .await
        .unwrap()
    }
}

fn big_stack<F: Future<Output = ()>>(f: impl FnOnce() -> F + Send + 'static) {
    // Приёмка длинная: в отладочной сборке её future не помещается в стек потока теста по умолчанию (2 МБ).
    let worker = std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread().enable_all().build().expect("среда tokio").block_on(f())
        })
        .expect("поток теста");
    if let Err(e) = worker.join() {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn ad_triggers() {
    big_stack(events);
}

async fn events() {
    let mut users = vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("vip", "Директоров", "Виктор", 3).protected(),
        FakeUser::person("svc-pult-writer", "Служебный", "Писатель", 4),
        FakeUser { account_expires: ago(400), ..FakeUser::person("history", "Давний", "Иван", 5) },
    ];
    for (i, login) in
        ["exp", "left", "noaccess", "bypult", "m1", "m2", "m3", "m4", "idle", "lag", "fresh"].into_iter().enumerate()
    {
        users.push(FakeUser::person(login, &format!("Сотрудник{login}"), "Имя", 20 + u8::try_from(i).unwrap()));
    }
    let Some(mut e) = env("", users, |d| d.add_group("Папка", &["exp", "left", "bypult"])).await else { return };
    let mut eng1 = e.engineer("eng1").await;
    e.writer(&["Папка"], "").await;
    let folder = e.resource("Папка", "Папка", "admin").await;
    for login in ["exp", "left", "bypult"] {
        e.granted(folder, login).await;
    }

    // --- По умолчанию всё выключено; инженеру без права настройки недоступны ---
    assert_eq!(e.pass().await, 0);
    assert_eq!(e.event("history").await, None);
    let (code, _) = eng1.get("/api/admin/directory/triggers").await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // --- Сценарий триггера: из поставки, сохранённый и включённый; без согласования — не подходит ---
    let (_, list) = e.admin.get("/api/admin/helpdesk/scenarios").await;
    let shipped = |code: &str| list.as_array().unwrap().iter().find(|s| s["code"] == code).unwrap().clone();
    let (disable, cleanup) = (shipped("account_disable"), shipped("access_cleanup"));
    let settings = |expired: Value, disabled: Value, inactive: Value| {
        json!({"expired": expired, "disabled": disabled, "inactive": inactive, "inactive_days": 90,
               "max_per_day": 3, "reconcile": false, "reconcile_days": 7})
    };
    let off = json!({"mode": "off"});
    let ticket = |s: &Value| json!({"mode": "ticket", "scenario_id": s["id"]});
    let body = settings(ticket(&disable), ticket(&cleanup), off.clone());
    let (code, b) = e.admin.put("/api/admin/directory/triggers", body.clone()).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "сценарий ещё выключен: {b}");
    for code in ["account_disable", "access_cleanup"] {
        e.shipped(code).await;
    }
    let person = e.person("exp").await;
    let (code, bare) = e
        .admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Без согласования", "category_id": disable["category_id"], "is_active": true,
                   "steps": [{"kind": "ad.disable", "title": "", "params": {"person": {"from": "const", "value": person}}}]}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{bare}");
    let (code, b) =
        e.admin.put("/api/admin/directory/triggers", settings(ticket(&bare), off.clone(), off.clone())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{b}");
    assert!(b["message"].as_str().unwrap().contains("согласования"), "{b}");

    // --- Включение: точка отсчёта, заявок по истории нет ---
    let (code, b) = e.admin.put("/api/admin/directory/triggers", body).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    assert_eq!((b["blocked"].clone(), b["held"].as_i64()), (Value::Null, Some(0)), "{b}");
    assert_eq!(e.pass().await, 0);
    assert_eq!(e.event("history").await, Some(("expired".into(), "baseline".into())));
    assert_eq!(e.tickets("history").await, 0);

    // --- Истекла: параллельный запуск, повтор и «перезапуск» дают одну заявку ---
    for login in ["exp", "vip", "svc-pult-writer"] {
        e.dir.set_user(login, |u| u.account_expires = ago(1));
    }
    e.sync().await;
    let (a, b, c) = tokio::join!(triggers::tick(&e.core), triggers::tick(&e.core), triggers::tick(&e.core));
    assert_eq!(a.unwrap() + b.unwrap() + c.unwrap(), 1);
    assert_eq!(e.pass().await, 0);
    assert_eq!(e.tickets("exp").await, 1);
    // Служебная учётка Pult и привилегированная — не события.
    assert_eq!((e.event("vip").await, e.event("svc-pult-writer").await), (None, None));
    let exp_dn = e.dir.user_dn("exp").unwrap();

    // --- Без согласования ничего не меняется; согласует не автор сценария ---
    let n = e.ticket("exp").await;
    pump(&e.core).await;
    let r = eng1.run(n).await;
    assert_eq!((r["source"].as_str(), r["status"].as_str()), (Some("trigger"), Some("waiting")), "{r}");
    let step = r["steps"][0]["id"].as_str().unwrap().to_string();
    let (code, b) =
        e.admin.post(&format!("/api/helpdesk/scenario-steps/{step}/decide"), json!({"approve": true})).await;
    assert_ne!(code, StatusCode::NO_CONTENT, "автор версии сам себе не согласует: {b}");
    let enabled = |e: &Env, login: &str| e.dir.snapshot().iter().find(|u| u.sam == login).unwrap().uac & 2 == 0;
    assert!(enabled(&e, "exp") && e.dir.members("Папка").contains(&exp_dn), "до согласования — как было");
    eng1.approve(n).await;
    pump(&e.core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "done", "{r}");
    assert!(!enabled(&e, "exp"), "учётка отключена");
    assert!(!e.dir.members("Папка").contains(&exp_dn), "доступ забран");

    // --- Отключены: вручную с доступом — событие; без доступа и самим Pult — нет ---
    let (code, op) = e
        .admin
        .post(
            "/api/directory/operations",
            json!({"kind": "user.disable", "person_id": e.person("bypult").await, "basis": "Проверка",
                   "idempotency_key": "test-disable-by-pult", "confirm": true}),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op}");
    pump(&e.core).await;
    assert!(!enabled(&e, "bypult"));
    e.dir.disable("left");
    e.dir.disable("noaccess");
    assert_eq!(e.pass().await, 1, "только отключённый вручную с доступом");
    assert_eq!(e.event("left").await, Some(("disabled".into(), "ticket".into())));
    assert_eq!((e.event("bypult").await, e.event("noaccess").await), (None, None));
    let n = e.ticket("left").await;
    let left_dn = e.dir.user_dn("left").unwrap();
    pump(&e.core).await;
    assert!(e.dir.members("Папка").contains(&left_dn), "без согласования ничего не отзывается");
    eng1.approve(n).await;
    pump(&e.core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "done", "{r}");
    assert!(!e.dir.members("Папка").contains(&left_dn));

    // --- Факт исчез и появился снова — новое событие ---
    e.dir.enable("exp");
    assert_eq!(e.pass().await, 1, "учётку включили с прежним сроком");
    assert_eq!(e.tickets("exp").await, 2);

    // --- Неудачная синхронизация не разбирается ---
    for login in ["m1", "m2", "m3", "m4"] {
        e.dir.set_user(login, |u| u.account_expires = ago(1));
    }
    let all = e.dir.replace_users(Vec::new());
    let (code, _) = e.admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
    assert_ne!(code, StatusCode::OK, "AD вернул пустую выборку");
    assert_eq!(triggers::tick(&e.core).await.unwrap(), 0);
    let (_, st) = e.admin.get("/api/admin/directory/triggers").await;
    assert_eq!(st["blocked"], "sync_failed", "{st}");
    e.dir.replace_users(all);

    // --- Больше предела за сутки (3 заявки уже есть) — одно предупреждение вместо заявок ---
    assert_eq!(e.pass().await, 4);
    assert_eq!(e.event("m1").await, Some(("expired".into(), "held".into())));
    assert_eq!(e.tickets("m1").await, 0);
    assert_eq!(e.pass().await, 0);
    assert_eq!(e.unread("admin", "helpdesk.ad_events_held").await, 1);
    let (_, list) = e.admin.get("/api/admin/directory/triggers/events?status=held").await;
    assert_eq!((list["total"].as_i64(), list["open"].as_i64()), (Some(4), Some(4)), "{list}");
    let held = |i: usize| list["items"][i]["id"].as_str().unwrap().to_string();
    // Решает человек: заявка кнопкой — одна; разобрано без заявки.
    let uri = format!("/api/admin/directory/triggers/events/{}/ticket", held(0));
    let (code, b) = eng1.post(&uri, json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{b}");
    let (code, b) = e.admin.post(&uri, json!({})).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    let (code, _) = e.admin.post(&uri, json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "вторая заявка по событию");
    let (code, _) = e.admin.post(&format!("/api/admin/directory/triggers/events/{}/dismiss", held(1)), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT);

    // --- Прерванный запуск: событие записано, а заявки ещё нет — её создаст следующий, и только одну ---
    sqlx::query("UPDATE ad_trigger_events SET status = 'new' WHERE id = $1::uuid")
        .bind(held(2))
        .execute(&e.core.db)
        .await
        .unwrap();
    for _ in 0..2 {
        triggers::tick(&e.core).await.unwrap();
        assert_eq!(e.tickets("m3").await, 1);
    }

    // --- «Не входили»: отчёт; запас на задержку lastLogonTimestamp; новая учётка без входа — не причина ---
    let report = json!({"mode": "report"});
    let (code, b) = e.admin.put("/api/admin/directory/triggers", settings(off.clone(), off.clone(), report)).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    assert_eq!(e.pass().await, 0);
    let created = time::OffsetDateTime::now_utc().date();
    let created = format!("{}{:02}{:02}000000.0Z", created.year(), u8::from(created.month()), created.day());
    e.logon("idle", 105).await;
    e.logon("lag", 95).await;
    e.logon("fresh", 0).await;
    e.dir.set_user("fresh", |u| {
        u.last_logon = 0;
        u.extra.insert("whenCreated".into(), created);
    });
    assert_eq!(e.pass().await, 1);
    assert_eq!(e.event("idle").await, Some(("inactive".into(), "report".into())));
    assert_eq!((e.event("lag").await, e.event("fresh").await), (None, None));
    assert_eq!(e.tickets("idle").await, 0, "отчёт заявок не создаёт");

    // --- Аудит: настройки, точка отсчёта, срабатывания, заявки, решения ---
    for action in ["settings", "baseline", "fired", "ticket", "dismiss"] {
        let n = e.scalar("SELECT count(*) FROM audit_log WHERE action = 'directory.trigger.' || $1", action).await;
        assert!(n > 0, "нет записи аудита: {action}");
    }
}

#[test]
fn access_reconciliation() {
    big_stack(reconciliation);
}

async fn reconciliation() {
    let users = ["admin", "owner", "other", "ok", "extra", "late", "byop"]
        .into_iter()
        .zip(1u8..)
        .map(|(l, i)| FakeUser::person(l, &format!("Фамилия{l}"), "Имя", i))
        .collect();
    let env = env("_rec", users, |d| {
        d.add_group("Папка", &["ok", "extra", "byop"]);
        d.add_group("Внутренняя", &["late"]);
        d.nest_group("Папка", "Внутренняя");
        d.add_group("Чужая", &["extra"]);
    });
    let Some(mut e) = env.await else { return };
    let mut owner = Browser::login(&e.app, "owner").await;
    let mut other = Browser::login(&e.app, "other").await;
    let folder = e.resource("Папка", "Папка", "owner").await;
    let alien = e.resource("Чужая", "Чужая", "admin").await;
    e.granted(folder, "ok").await;
    // Добавлен операцией каталога — тоже через Pult.
    sqlx::query(
        "INSERT INTO directory_operations (idempotency_key, kind, account_id, target_dn, group_dn, basis, requested_by, status, finished_at)
         SELECT 'test-add-member', 'group.add_member', a.id, a.dn, $1, 'Проверка', u.id, 'done', now()
           FROM ad_accounts a, users u JOIN ad_accounts ua ON ua.id = u.ad_account_id
          WHERE a.sam_account_name = 'byop' AND ua.sam_account_name = 'admin'",
    )
    .bind(Directory::group_dn("папка"))
    .execute(&e.core.db)
    .await
    .unwrap();

    // --- Выключено: не проверяется, владельцу показывать нечего ---
    assert_eq!(reconcile::tick(&e.core).await.unwrap(), 0);
    let (_, v) = owner.get("/api/helpdesk/access/reconciliation").await;
    assert_eq!(v, json!([]));
    let (code, b) = e.admin.put("/api/admin/directory/triggers", json!({"reconcile": true})).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    assert_eq!(reconcile::tick(&e.core).await.unwrap(), 2);

    // --- Владелец видит только свой ресурс; посторонний — ничего; ведущий каталог — все ---
    let logins = |r: &Value| -> Vec<String> {
        r["items"].as_array().unwrap().iter().map(|i| i["login"].as_str().unwrap().to_string()).collect()
    };
    let (_, v) = owner.get("/api/helpdesk/access/reconciliation").await;
    assert_eq!(v.as_array().unwrap().len(), 1, "{v}");
    assert_eq!((v[0]["status"].as_str(), logins(&v[0])), (Some("ok"), vec!["extra".to_string()]), "{v}");
    assert_eq!((v[0]["others"].as_i64(), v[0]["other_names"][0].as_str()), (Some(1), Some("Внутренняя")), "{v}");
    let (_, v) = other.get("/api/helpdesk/access/reconciliation").await;
    assert_eq!(v, json!([]));
    let (_, v) = e.admin.get("/api/helpdesk/access/reconciliation").await;
    assert_eq!(v.as_array().unwrap().len(), 2, "{v}");
    let uri = format!("/api/helpdesk/access/reconciliation/{alien}");
    let (code, _) = owner.post(&uri, json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // --- Уведомление — только когда набор изменился ---
    const KIND: &str = "helpdesk.access_reconcile";
    assert_eq!(e.unread("owner", KIND).await, 1);
    let again = |days: i32| {
        let db = e.core.db.clone();
        async move {
            sqlx::query("UPDATE access_reconciliations SET attempt_at = now() - make_interval(days => $1)")
                .bind(days)
                .execute(&db)
                .await
                .unwrap();
        }
    };
    assert_eq!(reconcile::tick(&e.core).await.unwrap(), 0, "ещё не пора");
    again(8).await;
    assert_eq!(reconcile::tick(&e.core).await.unwrap(), 2);
    assert_eq!(e.unread("owner", KIND).await, 1, "набор прежний");
    let late = e.dir.user_dn("late").unwrap();
    e.dir.set_group(&Directory::group_dn("Папка"), |g| g.members.push(late));
    again(8).await;
    reconcile::tick(&e.core).await.unwrap();
    assert_eq!(e.unread("owner", KIND).await, 2);

    // --- Выдача и отзыв, которые идут прямо сейчас, — не расхождение ---
    again(8).await;
    sqlx::query(
        "WITH t AS (INSERT INTO tickets (kind, title, status) VALUES ('request', 'Доступ', 'in_progress') RETURNING id)
         INSERT INTO access_requests (ticket_id, resource_id, person_id, status, pending)
         SELECT t.id, $1, $2, 'approved', 'grant' FROM t",
    )
    .bind(folder)
    .bind(e.person("extra").await)
    .execute(&e.core.db)
    .await
    .unwrap();
    sqlx::query("UPDATE access_requests SET pending = 'revoke' WHERE person_id = $1")
        .bind(e.person("ok").await)
        .execute(&e.core.db)
        .await
        .unwrap();
    // «byop»: убран уже после чтения группы; «late»: добавление выполняется.
    for (kind, login, status) in [("group.remove_member", "byop", "done"), ("group.add_member", "late", "running")] {
        sqlx::query(
            "INSERT INTO directory_operations (idempotency_key, kind, account_id, target_dn, group_dn, basis,
                                               requested_by, status, finished_at)
             SELECT 'test-' || $2, $1, a.id, a.dn, $3, 'Проверка', u.id, $4,
                    CASE WHEN $4 = 'done' THEN now() + interval '1 hour' END
               FROM ad_accounts a, users u JOIN ad_accounts ua ON ua.id = u.ad_account_id
              WHERE a.sam_account_name = $2 AND ua.sam_account_name = 'admin'",
        )
        .bind(kind)
        .bind(login)
        .bind(Directory::group_dn("Папка"))
        .bind(status)
        .execute(&e.core.db)
        .await
        .unwrap();
    }
    reconcile::tick(&e.core).await.unwrap();
    let (_, v) = owner.get("/api/helpdesk/access/reconciliation").await;
    assert_eq!(logins(&v[0]), Vec::<String>::new(), "{v}");
    // Выдача не состоялась — снова расхождение.
    sqlx::query("UPDATE access_requests SET pending = NULL WHERE status = 'approved'")
        .execute(&e.core.db)
        .await
        .unwrap();
    sqlx::query("UPDATE directory_operations SET status = 'failed', finished_at = now() WHERE status = 'running'")
        .execute(&e.core.db)
        .await
        .unwrap();
    again(8).await;
    reconcile::tick(&e.core).await.unwrap();
    let (_, v) = owner.get("/api/helpdesk/access/reconciliation").await;
    assert_eq!(logins(&v[0]), ["extra", "late"], "{v}");

    // --- Вручную — не чаще раза в минуту; у ресурса с новой группой — сразу ---
    let uri = format!("/api/helpdesk/access/reconciliation/{folder}");
    let (code, b) = e.admin.post(&uri, json!({})).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS, "{b}");
    let db = e.core.db.clone();
    let group = |cn: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query("UPDATE access_resources SET group_dn = $2 WHERE id = $1")
                .bind(folder)
                .bind(Directory::group_dn(cn))
                .execute(&db)
                .await
                .unwrap();
        }
    };
    // Прежний список к новой группе не относится, пока её не прочитали.
    group("Чужая").await;
    let (_, v) = owner.get("/api/helpdesk/access/reconciliation").await;
    assert_eq!((v[0]["status"].as_str(), logins(&v[0])), (Some("never"), vec![]), "{v}");
    let (code, v) = e.admin.post(&uri, json!({})).await;
    assert_eq!((code, logins(&v)), (StatusCode::OK, vec!["extra".to_string()]), "{v}");
    // Слишком большая и привилегированная — «не проверено», а не «расхождений нет».
    e.dir.add_privileged_group("Админы", 512);
    e.dir.add_group("Большая", &[]);
    e.dir.set_group(&Directory::group_dn("Большая"), |g| {
        g.members = (0..5001).map(|i| format!("CN=u{i},OU=Users,{BASE_DN}")).collect();
    });
    for (cn, why) in [("Админы", "privileged"), ("Большая", "too_many")] {
        group(cn).await;
        let (code, v) = e.admin.post(&uri, json!({})).await;
        assert_eq!(
            (code, v["status"].as_str(), v["reason"].as_str()),
            (StatusCode::OK, Some("unchecked"), Some(why)),
            "{v}"
        );
    }
    // Ресурс выключен: не проверяется и не показывается.
    let active = |on: bool| {
        let db = db.clone();
        async move {
            sqlx::query("UPDATE access_resources SET is_active = $2 WHERE id = $1")
                .bind(folder)
                .bind(on)
                .execute(&db)
                .await
                .unwrap();
        }
    };
    active(false).await;
    again(8).await;
    assert_eq!(reconcile::tick(&e.core).await.unwrap(), 1, "только «Чужая»");
    let (_, v) = owner.get("/api/helpdesk/access/reconciliation").await;
    assert_eq!(v, json!([]));
    let (code, _) = e.admin.post(&uri, json!({})).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    active(true).await;
    group("Папка").await;
    let (_, b) = e.admin.post(&uri, json!({})).await;
    assert_eq!(logins(&b), ["extra", "late"], "{b}");
    let told = e.unread("owner", KIND).await;
    again(1).await;

    // --- Группа не прочитана — «не проверено», прежний список остаётся ---
    e.dir.remove_group("Папка");
    let (code, v) = e.admin.post(&format!("/api/helpdesk/access/reconciliation/{folder}"), json!({})).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!((v["status"].as_str(), v["reason"].as_str()), (Some("unchecked"), Some("not_found")), "{v}");
    assert_eq!(logins(&v).len(), 2, "{v}");
    assert!(v["checked_at"].is_string(), "{v}");
    assert_eq!(reconcile::tick(&e.core).await.unwrap(), 1, "неудавшаяся проверка повторяется");
    assert_eq!(e.unread("owner", KIND).await, told, "сбой — не новость для владельца");
}

#[test]
fn ad_triggers_facts() {
    big_stack(facts);
}

/// Событие меняется и исчезает: до согласования, после него, вместе с порогом и режимом; действия самого Pult.
async fn facts() {
    let mut users: Vec<FakeUser> = ["admin", "eng1", "eng2"]
        .into_iter()
        .zip(1u8..)
        .map(|(l, i)| FakeUser::person(l, &format!("Фамилия{l}"), "Имя", i))
        .collect();
    let people = [
        "early", "after", "queued", "down", "gated", "comp", "idle1", "idle2", "gone", "held1", "held2", "rep",
        "fired", "undo", "flip",
    ];
    for (l, i) in people.into_iter().zip(20u8..) {
        users.push(FakeUser::person(l, &format!("Сотрудник{l}"), "Имя", i));
    }
    let member = ["early", "after", "queued", "down", "comp", "gone", "fired", "undo", "flip"];
    let fired_ou = format!("OU=Fired,{BASE_DN}");
    let env = env("_facts", users, |d| {
        d.add_ou(&fired_ou);
        d.add_group("Папка", &member);
        d.add_group("Вторая", &["comp"]);
    });
    let Some(mut e) = env.await else { return };
    let (mut eng1, mut eng2) = (e.engineer("eng1").await, e.engineer("eng2").await);
    e.writer(&["Папка", "Вторая"], &fired_ou).await;
    let folder = e.resource("Папка", "Папка", "admin").await;
    let second = e.resource("Вторая", "Вторая", "admin").await;
    for login in member {
        e.granted(folder, login).await;
    }
    let disable = e.shipped("account_disable").await;
    let cleanup = e.shipped("access_cleanup").await;
    let ticket = |s: &Value| json!({"mode": "ticket", "scenario_id": s["id"]});
    let report = json!({"mode": "report"});
    let settings = |expired: &Value, days: i64, max: i64| {
        json!({"expired": expired, "disabled": ticket(&cleanup), "inactive": {"mode": "report"},
               "inactive_days": days, "max_per_day": max, "reconcile": false, "reconcile_days": 7})
    };
    const URI: &str = "/api/admin/directory/triggers";
    let (code, b) = e.admin.put(URI, settings(&ticket(&disable), 90, 100)).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    assert_eq!(e.pass().await, 0);
    let enabled = |e: &Env, login: &str| e.dir.snapshot().iter().find(|u| u.sam == login).unwrap().uac & 2 == 0;
    let in_group = |e: &Env, login: &str, cn: &str| {
        let dn = e.dir.user_dn(login).unwrap();
        e.dir.members(cn).iter().any(|m| m.eq_ignore_ascii_case(&dn))
    };

    // --- Факт исчез до согласования: сценарий прекращён, в заявке заметка ---
    for login in ["early", "after", "queued", "down"] {
        e.dir.set_user(login, |u| u.account_expires = ago(1));
    }
    assert_eq!(e.pass().await, 4);
    pump(&e.core).await;
    let n = e.ticket("early").await;
    e.dir.set_user("early", |u| u.account_expires = 0);
    assert_eq!(e.pass().await, 0);
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "cancelled", "{r}");
    assert!(e.feed(n).await.contains("больше не актуально"), "{}", e.feed(n).await);
    let step = r["steps"][0]["id"].as_str().unwrap().to_string();
    let (code, b) = eng1.post(&format!("/api/helpdesk/scenario-steps/{step}/decide"), json!({"approve": true})).await;
    assert_ne!(code, StatusCode::NO_CONTENT, "согласовать уже нечего: {b}");
    pump(&e.core).await;
    assert!(enabled(&e, "early") && in_group(&e, "early", "Папка"));

    // --- Факт исчез после согласования, синхронизации ещё не было: перед шагом — живое чтение AD ---
    let n = e.ticket("after").await;
    eng1.approve(n).await;
    e.dir.set_user("after", |u| u.account_expires = 0);
    pump(&e.core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "cancelled", "{r}");
    assert!(enabled(&e, "after") && in_group(&e, "after", "Папка"), "ничего не изменено");
    assert!(e.feed(n).await.contains("Дальше ничего не меняется"), "{}", e.feed(n).await);
    let gone = e.scalar("SELECT count(*) FROM audit_log WHERE details->>'reason' = $1", "fact_gone").await;
    assert_eq!(gone, 2);

    // --- Исчез, когда операция каталога уже в очереди (увольнение, например, ждёт ещё одного согласования) ---
    let n = e.ticket("queued").await;
    eng1.approve(n).await;
    pult_helpdesk::scenario::tick(&e.core).await.unwrap();
    let kinds = [pult_helpdesk::scenario::STEP_JOB.to_string()];
    for j in pult_jobs::claim(&e.core.db, "test", Some(&kinds), 20, Duration::from_secs(60)).await.unwrap() {
        pult_helpdesk::scenario::run_job(&e.core, &j.payload, false).await.unwrap();
        pult_jobs::complete(&e.core.db, &j).await.unwrap();
    }
    let ops = "SELECT count(*) FROM directory_operations o JOIN ad_accounts a ON a.id = o.account_id
                WHERE a.sam_account_name = 'queued' AND o.status = $1";
    assert_eq!(e.scalar(ops, "queued").await, 1);
    e.dir.set_user("queued", |u| u.account_expires = 0);
    pump(&e.core).await;
    assert_eq!(e.scalar(ops, "failed").await, 1);
    assert_eq!(eng1.run(n).await["status"], "cancelled");
    assert!(enabled(&e, "queued") && in_group(&e, "queued", "Папка"));

    // --- AD недоступен: факт не считается верным — шаг падает, ничего не меняя ---
    let n = e.ticket("down").await;
    eng1.approve(n).await;
    let dc = "UPDATE ad_domains SET controllers = ARRAY[$1]";
    sqlx::query(dc).bind("127.0.0.1:1").execute(&e.core.db).await.unwrap();
    pult_helpdesk::scenario::tick(&e.core).await.unwrap();
    let jobs = pult_jobs::claim(&e.core.db, "test", Some(&kinds), 20, Duration::from_secs(60)).await.unwrap();
    assert!(!jobs.is_empty());
    for j in jobs {
        let r = pult_helpdesk::scenario::run_job(&e.core, &j.payload, false).await;
        assert!(r.is_err(), "повторить позже");
        pult_helpdesk::scenario::run_job(&e.core, &j.payload, true).await.unwrap();
        pult_jobs::complete(&e.core.db, &j).await.unwrap();
    }
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "stopped", "{r}");
    assert!(enabled(&e, "down") && in_group(&e, "down", "Папка"));
    sqlx::query(dc).bind(e._dc.endpoint()).execute(&e.core.db).await.unwrap();

    // --- Сценарий изменили между проверкой и запуском: заявки нет, событие — строка отчёта с причиной ---
    sqlx::raw_sql(
        "CREATE FUNCTION ungate() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             UPDATE scenario_versions SET steps = steps - 0; RETURN NEW; END $$;
         CREATE TRIGGER ungate AFTER INSERT ON tickets FOR EACH ROW EXECUTE FUNCTION ungate();",
    )
    .execute(&e.core.db)
    .await
    .unwrap();
    e.dir.set_user("gated", |u| u.account_expires = ago(1));
    assert_eq!(e.pass().await, 1);
    assert_eq!(e.event("gated").await, Some(("expired".into(), "report".into())));
    assert_eq!(e.tickets("gated").await, 0);
    sqlx::raw_sql("DROP TRIGGER ungate ON tickets").execute(&e.core.db).await.unwrap();
    assert_eq!(e.pass().await, 0);
    assert_eq!(e.tickets("gated").await, 0, "сама не повторяется");
    let (_, l) = e.admin.get(&format!("{URI}/events?kind=expired&status=report")).await;
    assert!(l["items"][0]["error"].as_str().unwrap().contains("согласования"), "{l}");

    // --- «Весь выданный доступ»: согласующий видит список; выданное позже остаётся ---
    e.dir.disable("comp");
    assert_eq!(e.pass().await, 1);
    pump(&e.core).await;
    let n = e.ticket("comp").await;
    let asked: String = sqlx::query_scalar(
        "SELECT s.result->>'approval_text' FROM scenario_run_steps s JOIN scenario_runs r ON r.id = s.run_id
           JOIN tickets t ON t.id = r.ticket_id WHERE t.number = $1 AND s.position = 1",
    )
    .bind(n)
    .fetch_one(&e.core.db)
    .await
    .unwrap();
    assert!(asked.contains("Будет забран доступ: Папка."), "{asked}");
    e.granted(second, "comp").await;
    eng1.approve(n).await;
    pump(&e.core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "done", "{r}");
    assert!(!in_group(&e, "comp", "Папка") && in_group(&e, "comp", "Вторая"));
    assert!(e.feed(n).await.contains("остаётся: Вторая."), "{}", e.feed(n).await);

    // --- Старая учётка без единого входа — событие; даты входа нет ---
    let mut old = FakeUser::person("never", "Сотрудникnever", "Имя", 60);
    old.last_logon = 0;
    old.extra.insert("whenCreated".into(), "20200101000000.0Z".into());
    e.dir.add(old);
    e.dir.set_user("never", |u| u.last_logon = 0);
    assert_eq!(e.pass().await, 1);
    let (_, l) = e.admin.get(&format!("{URI}/events?kind=inactive")).await;
    assert_eq!((l["total"].as_i64(), l["items"][0]["since"].clone()), (Some(1), Value::Null), "{l}");

    // --- Порог сменили при включённом триггере: подошедшие под новый — история, следующие — события ---
    e.logon("idle1", 60).await;
    let (code, b) = e.admin.put(URI, settings(&ticket(&disable), 30, 100)).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    assert_eq!(e.pass().await, 0);
    assert_eq!(e.event("idle1").await, Some(("inactive".into(), "baseline".into())));
    e.logon("idle2", 50).await;
    assert_eq!(e.pass().await, 1);
    assert_eq!(e.event("idle2").await, Some(("inactive".into(), "report".into())));

    // --- Пропала из выборки: отдельная строка отчёта, заявки нет и кнопкой ---
    let mut back: Vec<FakeUser> = e.dir.snapshot();
    back.retain(|u| u.sam == "gone");
    e.dir.remove("gone");
    assert_eq!(e.pass().await, 1);
    assert_eq!(e.event("gone").await, Some(("missing".into(), "report".into())));
    let (_, l) = e.admin.get(&format!("{URI}/events?kind=missing")).await;
    assert_eq!(l["items"][0]["since"], Value::Null, "{l}");
    let uri = format!("{URI}/events/{}/ticket", l["items"][0]["id"].as_str().unwrap());
    let (code, b) = e.admin.post(&uri, json!({})).await;
    assert_eq!((code, b["error"].as_str()), (StatusCode::BAD_REQUEST, Some("report_only")), "{b}");
    e.dir.add(back.remove(0));
    assert_eq!(e.pass().await, 0);

    // --- Придержанное защитой заявками на следующий день не становится ---
    let (code, b) = e.admin.put(URI, settings(&ticket(&disable), 30, 1)).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    for login in ["held1", "held2"] {
        e.dir.set_user(login, |u| u.account_expires = ago(1));
    }
    assert_eq!(e.pass().await, 2);
    sqlx::query("UPDATE ad_trigger_events SET detected_at = detected_at - interval '2 days'")
        .execute(&e.core.db)
        .await
        .unwrap();
    assert_eq!(e.pass().await, 0);
    assert_eq!(e.event("held1").await, Some(("expired".into(), "held".into())));
    assert_eq!(e.tickets("held1").await + e.tickets("held2").await, 0);

    // --- Отчёт → заявка: по старым событиям заявок нет ---
    let (code, b) = e.admin.put(URI, settings(&report, 30, 100)).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    e.dir.set_user("rep", |u| u.account_expires = ago(1));
    assert_eq!(e.pass().await, 1);
    let (code, b) = e.admin.put(URI, settings(&ticket(&disable), 30, 100)).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    assert_eq!(e.pass().await, 0);
    assert_eq!(e.event("rep").await, Some(("expired".into(), "report".into())));
    assert_eq!(e.tickets("rep").await, 0);

    // --- Страницы и «Разобрать все» по фильтру: заявок не создаёт, найденное после чтения не трогает ---
    let (_, l) = e.admin.get(&format!("{URI}/events?status=held&limit=1&offset=1")).await;
    assert_eq!((l["items"].as_array().unwrap().len(), l["total"].as_i64()), (1, Some(2)), "{l}");
    let uri = format!("{URI}/events/dismiss");
    let (code, _) = eng1.post(&uri, json!({"status": "held", "as_of": l["as_of"]})).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, b) = e.admin.post(&uri, json!({"status": "held", "as_of": "2020-01-01T00:00:00Z"})).await;
    assert_eq!((code, b["count"].as_i64()), (StatusCode::OK, Some(0)), "{b}");
    let before = e.scalar("SELECT count(*) FROM tickets WHERE $1 = ''", "").await;
    let (code, b) = e.admin.post(&uri, json!({"status": "held", "as_of": l["as_of"]})).await;
    assert_eq!((code, b["count"].as_i64()), (StatusCode::OK, Some(2)), "{b}");
    assert_eq!(e.scalar("SELECT count(*) FROM tickets WHERE $1 = ''", "").await, before);
    assert_eq!(e.event("rep").await, Some(("expired".into(), "report".into())), "не по фильтру");

    // --- Увольнение, возврат и откаты через Pult — не события, даже если доступ остался ---
    const OPS: &str = "/api/directory/operations";
    let body = |kind: &str, person: Uuid| {
        json!({"kind": kind, "person_id": person, "basis": "Проверка", "confirm": true,
               "idempotency_key": Uuid::now_v7().to_string()})
    };
    let fired = e.person("fired").await;
    let keep = "UPDATE access_requests SET status = 'done', pending = NULL, dispatched_at = NULL, revoked_at = NULL
                 WHERE person_id = $1";
    let (code, off) = e.admin.post(OPS, body("user.offboard", fired)).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{off}");
    let id = off["id"].as_str().unwrap().to_string();
    let (code, b) = eng2.post(&format!("{OPS}/{id}/decision"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    pump(&e.core).await;
    assert!(!enabled(&e, "fired"));
    sqlx::query(keep).bind(fired).execute(&e.core.db).await.unwrap();
    assert_eq!((e.pass().await, e.event("fired").await), (0, None), "увольнение");
    let revert = json!({"idempotency_key": "facts-revert-1", "confirm": null});
    let (code, b) = e.admin.post(&format!("{OPS}/{id}/revert"), revert).await;
    assert_eq!((code, b["operation"]["kind"].as_str()), (StatusCode::OK, Some("user.reinstate")), "{b}");
    pump(&e.core).await;
    assert!(enabled(&e, "fired"));
    assert_eq!((e.pass().await, e.event("fired").await), (0, None), "возврат");
    // Отключили, откатили (включение), откатили откат (снова отключение).
    let (code, op) = e.admin.post(OPS, body("user.disable", e.person("undo").await)).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op}");
    pump(&e.core).await;
    let mut last = op["id"].as_str().unwrap().to_string();
    for (key, on) in [("facts-revert-2", true), ("facts-revert-3", false)] {
        let (code, b) =
            e.admin.post(&format!("{OPS}/{last}/revert"), json!({"idempotency_key": key, "confirm": null})).await;
        assert_eq!(code, StatusCode::OK, "{b}");
        pump(&e.core).await;
        assert_eq!(enabled(&e, "undo"), on);
        last = b["operation"]["id"].as_str().unwrap().to_string();
        assert_eq!((e.pass().await, e.event("undo").await), (0, None), "откат: {key}");
    }

    // --- Pult отключил и сразу включил; потом отключили вручную — событие есть ---
    let flip = e.person("flip").await;
    for kind in ["user.disable", "user.enable"] {
        let (code, op) = e.admin.post(OPS, body(kind, flip)).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{op}");
        pump(&e.core).await;
    }
    e.dir.disable("flip");
    assert_eq!(e.pass().await, 1);
    assert_eq!(e.event("flip").await, Some(("disabled".into(), "ticket".into())));
}

#[tokio::test]
async fn ad_triggers_migration() {
    const R4: i64 = 20261212000000;
    let Some(pool) = database("_mig").await else { return };
    let all = sqlx::migrate!("../../migrations");
    let before: Vec<_> = all.iter().filter(|m| m.version < R4).cloned().collect();
    sqlx::migrate::Migrator { migrations: before.into(), ..sqlx::migrate::Migrator::DEFAULT }
        .run(&pool)
        .await
        .expect("миграции до Р4");
    // Домен с отметкой синхронизации, учётки и сценарий администратора с именем, которое займёт поставка.
    sqlx::raw_sql(
        "INSERT INTO ad_domains (id, dns_name, base_dn, controllers, tls_mode, bind_dn, bind_secret, sync_state)
         VALUES ('00000000-0000-0000-0000-000000000001', 'corp.local', 'DC=corp,DC=local', '{dc.corp.local}', 'ldaps',
                 'CN=svc,DC=corp,DC=local', decode('00', 'hex'), '{\"usn\": 5}');
         INSERT INTO ad_accounts (domain_id, object_guid, sam_account_name, dn, user_account_control, is_enabled, last_logon)
         SELECT '00000000-0000-0000-0000-000000000001', uuid_v7(), 'u' || g, 'CN=u' || g || ',DC=corp,DC=local', 512, g > 1, now()
           FROM generate_series(1, 3) g;
         INSERT INTO scenarios (name, description) VALUES ('Учётка не используется: отключить', '');",
    )
    .execute(&pool)
    .await
    .expect("данные до Р4");
    all.run(&pool).await.expect("миграция Р4 на заполненной базе");
    let (accounts, unread, logon): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE facts_at IS NULL AND NOT is_protected AND disabled_at IS NULL), count(last_logon)
           FROM ad_accounts",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((accounts, unread, logon), (3, 3, 3), "учётки на месте, факты прочитает синхронизация");
    let state: Value = sqlx::query_scalar("SELECT sync_state FROM ad_domains").fetch_one(&pool).await.unwrap();
    assert_eq!(state, json!({}), "следующая синхронизация — полная");
    let names: Vec<(String, bool)> = sqlx::query_as(
        "SELECT name, is_active FROM scenarios WHERE code IN ('access_cleanup', 'account_disable') ORDER BY code",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        names,
        [
            ("Отключён в AD: забрать доступ".to_string(), false),
            ("Учётка не используется: отключить (Pult)".to_string(), false)
        ]
    );
    let on: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM ad_trigger_state)").fetch_one(&pool).await.unwrap();
    assert!(!on, "триггеры выключены");
}
