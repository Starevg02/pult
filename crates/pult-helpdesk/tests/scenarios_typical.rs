//! Типовые сценарии робота, этап Р3 (ADR-0008), на настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.
//!
//! Поставка: сценарии и их категории выключены, версия без автора; сохранение делает версию от имени
//! сохранившего. Каждый типовой сценарий формой каталога услуг до конца: приём (учётка, карточка «новой учётки»,
//! пропуск шага по условию, принтеры кабинета пунктом чек-листа), перевод (смена профиля — группы прежнего и
//! нового, карточка, принтер кабинета запросом доступа), увольнение (согласование каталога, архивная OU),
//! временный сотрудник (срок учётки по часовому поясу, отключение после последнего дня).
//! Согласующий видит ФИО, профиль и кабинет; перевод пишет подразделение нового профиля; смена профиля после сбоя
//! посередине доделывает сохранённый список операций без повторов; в справочнике уже новое подразделение —
//! понятная ошибка, «Продолжить» после правки; «Продолжить» у принтеров не задваивает пункт чек-листа.
//! Отказы: без согласования второго инженера сценарий не сохраняется, отказ в согласовании ничего не меняет,
//! учётка вне области, привилегированная и служебная учётка Pult (в настройках — UPN) — шаг останавливается.
//! Отдельно: мастер переводит поставку (и название с «(Pult)»), повторная поставка ничего не добавляет.
//! Ожидание даты: не раньше полуночи даты по часовому поясу Helpdesk.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, FromRef},
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use pult_core::{Core, Module, Secret, api::CoreModule, crypto::SecretBox, l10n::Lang, session::CookiePolicy};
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

    /// Запуски сценариев заявки; первый.
    async fn run(&mut self, n: i64) -> Value {
        let (code, r) = self.get(&format!("/api/helpdesk/tickets/{n}/scenarios")).await;
        assert_eq!(code, StatusCode::OK, "{r}");
        r.as_array().unwrap().first().cloned().unwrap_or_else(|| panic!("в заявке {n} нет запуска"))
    }

    /// Решение по шагу-согласованию.
    async fn decide(&mut self, step: &Value, approve: bool) {
        let id = step["id"].as_str().unwrap();
        let (code, b) =
            self.post(&format!("/api/helpdesk/scenario-steps/{id}/decide"), json!({"approve": approve})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }

    /// Текст согласования, которое ждёт меня в заявке `n`.
    async fn approval_text(&mut self, n: i64) -> String {
        let (code, list) = self.get("/api/helpdesk/scenario-approvals").await;
        assert_eq!(code, StatusCode::OK, "{list}");
        let a = list.as_array().unwrap().iter().find(|a| a["ticket_number"] == n).cloned();
        let a = a.unwrap_or_else(|| panic!("согласования по заявке {n} нет: {list}"));
        a["text"].as_str().unwrap_or_default().to_string()
    }

    /// Отметить пункт чек-листа шага.
    async fn item_done(&mut self, n: i64, step: &Value) {
        let item = step["checklist_item_id"].as_str().unwrap_or_else(|| panic!("у шага нет пункта: {step}"));
        let (code, b) = self.put(&format!("/api/helpdesk/tickets/{n}/checklist/{item}"), json!({"done": true})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
}

async fn db(suffix: &str) -> Option<PgPool> {
    let Ok(url) = std::env::var("PULT_TEST_DATABASE_URL") else {
        assert!(std::env::var("CI").is_err(), "в CI нужен PULT_TEST_DATABASE_URL");
        eprintln!("PULT_TEST_DATABASE_URL не задан — интеграционный тест пропущен");
        return None;
    };
    let name = format!("pult_typical{suffix}_{}", std::process::id());
    let mut c = PgConnection::connect(&url).await.expect("подключение");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .execute(&mut c)
        .await
        .expect("удаление старой базы");
    sqlx::query(&format!("CREATE DATABASE {name}")).execute(&mut c).await.expect("создание базы");
    let (base, _) = url.rsplit_once('/').unwrap();
    let pool = PgPool::connect(&format!("{base}/{name}")).await.expect("подключение к тестовой базе");
    sqlx::migrate!("../../migrations").run(&pool).await.expect("миграции");
    Some(pool)
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap_or_else(|| panic!("нет id: {v}")).to_string()
}

/// Очередь задач — так же, как её разбирает сервер: проход сценариев, шаги, операции каталога, робот выдачи.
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

/// Проход сценариев (ожидания дат) и очередь.
async fn tick(core: &Core) {
    let _ = pult_helpdesk::scenario::tick(core).await.unwrap();
    pump(core).await;
}

fn c(v: Value) -> Value {
    json!({"from": "const", "value": v})
}

fn step(kind: &str, params: Value) -> Value {
    json!({"kind": kind, "title": "", "params": params})
}

fn statuses(run: &Value) -> Vec<String> {
    run["steps"].as_array().unwrap().iter().map(|s| s["status"].as_str().unwrap().to_string()).collect()
}

/// Учётка поддельного DC по фамилии.
fn fake(dir: &Directory, sn: &str) -> FakeUser {
    dir.snapshot().into_iter().find(|u| u.sn.as_deref() == Some(sn)).unwrap_or_else(|| panic!("нет учётки {sn}"))
}

fn attr(dir: &Directory, sn: &str, name: &str) -> Option<String> {
    fake(dir, sn).extra.get(name).cloned()
}

#[test]
fn typical_scenarios() {
    // Приёмка длинная: в отладочной сборке её future не помещается в стек потока теста по умолчанию (2 МБ).
    let worker = std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("среда tokio")
                .block_on(acceptance())
        })
        .expect("поток теста");
    if let Err(e) = worker.join() {
        std::panic::resume_unwind(e);
    }
}

async fn acceptance() {
    let Some(pool) = db("").await else { return };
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

    // --- Поставка: выключены, версия без автора, категории с формами тоже выключены ---
    let shipped: Vec<(String, bool, Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT c.code, c.is_active, v.created_by, k.is_active FROM scenarios c
           JOIN scenario_versions v ON v.scenario_id = c.id AND v.version = c.version
           JOIN ticket_categories k ON k.id = c.category_id AND k.scenario_id = c.id
          WHERE c.code IS NOT NULL ORDER BY c.code",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        shipped,
        ["access_cleanup", "account_disable", "offboarding", "onboarding", "temporary", "transfer"]
            .map(|c| (c.to_string(), false, None, false))
            .to_vec()
    );

    let new_ou = format!("OU=New,OU=Staff,{BASE_DN}");
    let fired = format!("OU=Fired,{BASE_DN}");
    let other_ou = format!("OU=Other,{BASE_DN}");
    let mut alien = FakeUser::person("alien", "Чужаков", "Пётр", 9);
    alien.dn_override = Some(format!("CN=Чужаков Пётр,{other_ou}"));
    let dir = Directory::new(vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("eng2", "Инженеров", "Второй", 3),
        FakeUser::person("boss", "Начальников", "Борис", 4),
        FakeUser::person("emp", "Сотрудников", "Иван", 5),
        FakeUser::person("leaver", "Уходящий", "Олег", 6),
        FakeUser::person("vip", "Директоров", "Виктор", 7).protected(),
        alien,
        FakeUser::person("mover", "Переводов", "Марк", 10),
        // Учётка записи Pult (в настройках домена — UPN `svc-pult-writer@pult.test`).
        FakeUser::person("svc-pult-writer", "Служебный", "Писатель", 11),
    ]);
    for ou in [&new_ou, &fired, &other_ou] {
        dir.add_ou(ou);
    }
    dir.add_group("Бухгалтерия", &["emp", "mover"]);
    dir.add_group("Склад", &[]);
    dir.add_group("PRN-305", &[]);
    let [g1, g2, gprn] = ["Бухгалтерия", "Склад", "PRN-305"].map(Directory::group_dn);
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
            files_dir: std::env::temp_dir().join(format!("pult-typical-{}", std::process::id())),
        },
    };
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .merge(<CoreModule as Module<St>>::routes(&CoreModule))
        .merge(<PeopleModule as Module<St>>::routes(&PeopleModule))
        .merge(<HelpdeskModule as Module<St>>::routes(&HelpdeskModule))
        .merge(<DirectoryModule as Module<St>>::routes(&DirectoryModule))
        .split_for_parts();
    let app: Router = router.with_state(st.clone());

    let mut admin = Browser::login(&app, "admin").await;
    let (code, s) = admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
    assert_eq!(code, StatusCode::OK, "{s}");
    let mut eng1 = Browser::login(&app, "eng1").await;
    let mut eng2 = Browser::login(&app, "eng2").await;
    let mut boss = Browser::login(&app, "boss").await;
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
    let (u1, u2) = (one(USER, "eng1").await, one(USER, "eng2").await);
    let (boss_p, emp, leaver, vip, alien_p, eng2_p) = (
        one(PERSON, "boss").await,
        one(PERSON, "emp").await,
        one(PERSON, "leaver").await,
        one(PERSON, "vip").await,
        one(PERSON, "alien").await,
        one(PERSON, "eng2").await,
    );
    let (mover, writer_p) = (one(PERSON, "mover").await, one(PERSON, "svc-pult-writer").await);
    let boss_dn = fake(&dir, "Начальников").dn();

    // Права AD — у роли инженеров и у роли «Робот» (сами они роли «Робот» не выдаются).
    const AD: [&str; 9] = [
        "directory.group.add_member",
        "directory.group.remove_member",
        "directory.user.enable",
        "directory.user.create",
        "directory.user.edit",
        "directory.user.flags",
        "directory.user.offboard",
        "directory.user.move",
        "directory.account.view",
    ];
    sqlx::query("INSERT INTO roles (code, name) VALUES ('ad_ops', 'Операции AD')").execute(&pool).await.unwrap();
    let (code, b) = admin.put("/api/admin/roles/ad_ops/permissions", json!({"permissions": AD})).await;
    assert!(code.is_success(), "{b}");
    for u in [u1, u2] {
        let (code, b) =
            admin.put(&format!("/api/admin/users/{u}/roles"), json!({"roles": ["engineer", "ad_ops"]})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
    sqlx::query(
        "INSERT INTO role_permissions (role_id, permission) SELECT r.id, p FROM roles r, unnest($1::text[]) p
          WHERE r.code = 'robot' ON CONFLICT DO NOTHING",
    )
    .bind(AD.to_vec())
    .execute(&pool)
    .await
    .unwrap();
    let admin_cookies = admin.cookies.clone();
    // Настройки каталога с этими разрешёнными группами.
    let directory = |groups: Vec<&String>| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        let body = json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS,
               "user_ous": [format!("OU=Users,{BASE_DN}"), new_ou], "groups": groups,
               "attributes": ["title", "department", "physicalDeliveryOfficeName", "manager"],
               "create_ous": [new_ou], "create_requires_approval": false, "require_ticket": true,
               "archive_ou": fired});
        async move {
            let (code, cfg) = admin.put("/api/admin/directory", body).await;
            assert_eq!(code, StatusCode::OK, "{cfg}");
        }
    };
    directory(vec![&g1, &g2, &gprn]).await;
    // Профили: «Бухгалтерия» — профиль подразделения сотрудника (прежний при переводе), «Склад» — новый.
    // Подразделение профиля пишется в карточку AD (department) при приёме и переводе.
    let department = |name: &'static str| {
        let pool = pool.clone();
        async move {
            let id: Uuid = sqlx::query_scalar("INSERT INTO departments (name) VALUES ($1) RETURNING id")
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap();
            id
        }
    };
    let (dept, stock) = (department("Бухгалтерия").await, department("Склад").await);
    let set_department = |person: Uuid, d: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query("UPDATE persons SET department_id = $2 WHERE id = $1")
                .bind(person)
                .bind(d)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    set_department(emp, dept).await;
    let profile_body = |name: &str, groups: Vec<&String>, d: Uuid| json!({"name": name, "ou": new_ou, "groups": groups, "upn_suffix": "pult.test", "department_id": d});
    let mut profile_ids = HashMap::new();
    for (name, group, d) in [("Бухгалтерия", &g1, dept), ("Склад", &g2, stock)] {
        let (code, p) = admin.post("/api/admin/directory/profiles", profile_body(name, vec![group], d)).await;
        assert_eq!(code, StatusCode::CREATED, "{p}");
        profile_ids.insert(name, id(&p));
    }
    let (code, r) = admin
        .put(
            "/api/admin/helpdesk/access/robot",
            json!({"auto_grant": false, "max_per_hour": 100, "mass_threshold": 20}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{r}");
    let (_, site) =
        admin.post("/api/admin/sites", json!({"name": "Офис А", "timezone": "Europe/Moscow", "is_active": true})).await;
    let site = id(&site);
    let (code, r) = admin.put(&format!("/api/admin/sites/{site}/engineers"), json!({"l1": [u1, u2], "l2": []})).await;
    assert!(code.is_success(), "{r}");
    // Принтеры: в кабинете 101 — без группы (пунктом чек-листа), в 305 — с группой, заведённой ресурсом доступа.
    let (code, res) = admin
        .post(
            "/api/admin/helpdesk/access/resources",
            json!({"kind": "printer", "name": "Принтер 305", "group_dn": gprn, "owner_id": eng2_p}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{res}");
    for (name, room, attrs) in [
        ("МФУ 101", "101", json!({"model": "Kyocera 2040", "ip": "10.0.0.16"})),
        ("Принтер 305", "305", json!({"model": "HP 400", "ip": "10.0.0.15", "group_dn": gprn})),
    ] {
        sqlx::query(
            "INSERT INTO assets (type_id, name, room, attributes)
             SELECT id, $1, $2, $3 FROM asset_types WHERE code = 'printer'",
        )
        .bind(name)
        .bind(room)
        .bind(attrs)
        .execute(&pool)
        .await
        .unwrap();
    }

    // --- Типовой сценарий: сохранение — версия от имени сохранившего; включение сценария и категории ---
    let (_, list) = admin.get("/api/admin/helpdesk/scenarios").await;
    let typical = |code: &str| list.as_array().unwrap().iter().find(|s| s["code"] == code).unwrap().clone();
    let (onboarding, offboarding, transfer, temporary) =
        (typical("onboarding"), typical("offboarding"), typical("transfer"), typical("temporary"));
    // Без согласования второго инженера шаги AD с целью из формы не сохранить: руководитель из формы — выбор
    // заявителя, такое согласование целей не открывает.
    let mut no_engineer = onboarding.clone();
    no_engineer["steps"].as_array_mut().unwrap().retain(|s| s["params"]["approver"]["value"] != "engineer");
    let body = |s: &Value, active: bool| {
        json!({"name": s["name"], "description": s["description"], "category_id": s["category_id"],
               "is_active": active, "steps": s["steps"]})
    };
    let (code, e) =
        admin.put(&format!("/api/admin/helpdesk/scenarios/{}", id(&onboarding)), body(&no_engineer, true)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{e}");
    assert!(e["message"].as_str().unwrap_or_default().contains("Согласование"), "{e}");
    let (_, cats) = admin.get("/api/helpdesk/categories?all=true").await;
    let mut cat_of = HashMap::new();
    for s in [&onboarding, &offboarding, &transfer, &temporary] {
        let (code, saved) = admin.put(&format!("/api/admin/helpdesk/scenarios/{}", id(s)), body(s, true)).await;
        assert_eq!(code, StatusCode::OK, "{saved}");
        assert_eq!((saved["version"].as_i64(), saved["is_active"].as_bool()), (Some(2), Some(true)), "{saved}");
        assert_eq!(saved["code"], s["code"], "{saved}");
        let cat_id = s["category_id"].as_str().unwrap();
        let mut cat = cats.as_array().unwrap().iter().find(|c| c["id"] == cat_id).unwrap().clone();
        cat["is_active"] = json!(true);
        let (code, b) = admin.put(&format!("/api/admin/helpdesk/categories/{cat_id}"), cat).await;
        assert!(code.is_success(), "{b}");
        cat_of.insert(s["code"].as_str().unwrap().to_string(), cat_id.to_string());
    }
    let author: Option<Uuid> = sqlx::query_scalar(
        "SELECT v.created_by FROM scenarios c JOIN scenario_versions v ON v.scenario_id = c.id AND v.version = c.version
          WHERE c.code = 'onboarding'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let admin_u: Uuid = one(USER, "admin").await;
    assert_eq!(author, Some(admin_u), "автор версии — сохранивший");
    // Копия — свой сценарий без кода поставки.
    let (code, copy) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Приём (копия)", "category_id": onboarding["category_id"], "is_active": false,
                   "steps": onboarding["steps"]}),
        )
        .await;
    assert_eq!((code, copy["code"].clone()), (StatusCode::CREATED, Value::Null), "{copy}");

    let today: String =
        sqlx::query_scalar("SELECT (now() AT TIME ZONE 'Europe/Moscow')::date::text").fetch_one(&pool).await.unwrap();
    let day = |offset: i32| {
        let pool = pool.clone();
        async move {
            let d: String = sqlx::query_scalar("SELECT ((now() AT TIME ZONE 'Europe/Moscow')::date + $1)::text")
                .bind(offset)
                .fetch_one(&pool)
                .await
                .unwrap();
            d
        }
    };
    let form_ticket = |code: &'static str, title: &'static str, answers: Value| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        let body = json!({"title": title, "site_id": site, "category_id": cat_of[code], "form_answers": answers});
        async move {
            let (code, t) = admin.post("/api/helpdesk/tickets", body).await;
            assert_eq!(code, StatusCode::CREATED, "{t}");
            let n = t["number"].as_i64().unwrap();
            let (code, b) = admin.post(&format!("/api/helpdesk/tickets/{n}/assign"), json!({"assignee_id": u1})).await;
            assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
            n
        }
    };

    // ================================================================ Приём
    let n = form_ticket(
        "onboarding",
        "Приём Новикова",
        json!({"last_name": "Новиков", "first_name": "Никита", "profile": "Бухгалтерия", "position": "Бухгалтер",
               "room": "101", "manager": boss_p, "start": today}),
    )
    .await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!((r["source"].as_str(), r["status"].as_str()), (Some("form"), Some("waiting")), "{r}");
    assert_eq!(r["steps"][0]["approver_kind"], "manager", "{r}");
    // Согласующий видит, кого и куда принимают.
    let text = boss.approval_text(n).await;
    for part in ["Новиков Никита", "«Бухгалтерия»", "кабинет 101", "Бухгалтер"]
    {
        assert!(text.contains(part), "{part} в тексте согласования: {text}");
    }
    // Руководитель из формы согласует; второй инженер — тоже (ни заявитель, ни тот, за кого действует робот).
    boss.decide(&r["steps"][0], true).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(statuses(&r)[..2], ["done", "waiting"], "{r}");
    assert!(eng1.approval_text(n).await.contains("Новиков Никита"), "текст и у второго инженера");
    eng1.decide(&r["steps"][1], true).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(
        statuses(&r)[..7],
        ["done", "done", "done", "done", "done", "skipped", "waiting"],
        "учётка, карточка, срок пропущен (последний день не указан), принтеры ждут пункта: {r}"
    );
    let novikov = fake(&dir, "Новиков");
    assert!(novikov.dn().ends_with(&new_ou), "учётка в OU профиля: {}", novikov.dn());
    assert!(dir.members("Бухгалтерия").contains(&novikov.dn()), "группы профиля");
    assert_eq!(attr(&dir, "Новиков", "title").as_deref(), Some("Бухгалтер"));
    assert_eq!(attr(&dir, "Новиков", "department").as_deref(), Some("Бухгалтерия"), "подразделение профиля");
    assert_eq!(attr(&dir, "Новиков", "physicalDeliveryOfficeName").as_deref(), Some("101"));
    assert_eq!(attr(&dir, "Новиков", "manager").as_deref(), Some(boss_dn.as_str()), "руководитель — DN из справочника");
    assert_eq!(novikov.account_expires, 0, "срок не ставился");
    let item: String = sqlx::query_scalar("SELECT title FROM ticket_checklist_items WHERE id = $1::uuid")
        .bind(r["steps"][6]["checklist_item_id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(item.contains("кабинет 101") && item.contains("Kyocera 2040 (10.0.0.16)"), "{item}");
    // «Продолжить» после остановки шага принтеров не добавляет второй такой же пункт чек-листа.
    let printers_step = r["steps"][6].clone();
    sqlx::query("UPDATE scenario_run_steps SET status = 'failed', error = 'сбой' WHERE id = $1::uuid")
        .bind(printers_step["id"].as_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE scenario_runs SET status = 'stopped' WHERE id = $1::uuid")
        .bind(r["id"].as_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let (code, b) = eng1.post(&format!("/api/helpdesk/scenario-runs/{}/resume", id(&r)), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["steps"][6]["status"], "waiting", "{r}");
    assert_eq!(r["steps"][6]["checklist_item_id"], printers_step["checklist_item_id"], "тот же пункт: {r}");
    let items: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ticket_checklist_items i JOIN tickets t ON t.id = i.ticket_id
          WHERE t.number = $1 AND i.title LIKE 'Подключить принтеры%'",
    )
    .bind(n)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(items, 1, "пункт принтеров не задвоен");
    eng1.item_done(n, &r["steps"][6]).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!((r["steps"][7]["status"].as_str(), r["steps"][7]["password"].as_bool()), (Some("waiting"), Some(true)));
    eng1.item_done(n, &r["steps"][7]).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    eng1.item_done(n, &r["steps"][8]).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "done", "{r}");
    let (_, t) = eng1.get(&format!("/api/helpdesk/tickets/{n}")).await;
    assert_eq!(t["ticket"]["status"], "resolved", "{t}");

    // ================================================================ Перевод
    // Сбой посередине смены профиля: группа нового профиля не разрешена в настройках — из прежней робот убрать
    // успел, добавить нет. После «Продолжить» — тот же список операций, без повторов, даже если профиль изменили.
    directory(vec![&g1, &gprn]).await;
    let n = form_ticket(
        "transfer",
        "Перевод Сотрудникова",
        json!({"who": emp, "profile": "Склад", "position": "Кладовщик", "manager": boss_p, "room": "305",
               "date": today}),
    )
    .await;
    pump(&core).await;
    let r = eng1.run(n).await;
    let text = boss.approval_text(n).await;
    for part in ["Сотрудников Иван", "«Склад»", "кабинет 305", "Кладовщик"] {
        assert!(text.contains(part), "{part} в тексте согласования: {text}");
    }
    boss.decide(&r["steps"][0], true).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert!(eng2.approval_text(n).await.contains("Сотрудников Иван"), "текст и у второго инженера");
    eng2.decide(&r["steps"][1], true).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!((r["status"].as_str(), r["steps"][3]["status"].as_str()), (Some("stopped"), Some("failed")), "{r}");
    let emp_dn = fake(&dir, "Сотрудников").dn();
    assert!(!dir.members("Бухгалтерия").contains(&emp_dn), "из прежней группы убрана до сбоя");
    assert!(!dir.members("Склад").contains(&emp_dn), "в новую не добавлена");
    // Причину устранили (группа разрешена); профиль тем временем расширили — повтор его не подхватывает.
    directory(vec![&g1, &g2, &gprn]).await;
    let wider = profile_body("Склад", vec![&g2, &gprn], stock);
    let (code, b) = admin.put(&format!("/api/admin/directory/profiles/{}", profile_ids["Склад"]), wider).await;
    assert!(code.is_success(), "{b}");
    let (code, b) = eng1.post(&format!("/api/helpdesk/scenario-runs/{}/resume", id(&r)), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(statuses(&r)[..6], ["done", "done", "done", "done", "done", "waiting"], "{r}");
    assert!(!dir.members("Бухгалтерия").contains(&emp_dn), "убрана из группы прежнего профиля");
    assert!(dir.members("Склад").contains(&emp_dn), "добавлена в группу нового");
    assert!(!dir.members("PRN-305").contains(&emp_dn), "список операций — первого выполнения, не изменённого профиля");
    let ops: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, group_dn FROM directory_operations
          WHERE idempotency_key LIKE 'robot:scn:' || $1 || ':%' AND status = 'done' ORDER BY kind",
    )
    .bind(r["steps"][3]["id"].as_str().unwrap())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        ops,
        [("group.add_member".to_string(), g2.clone()), ("group.remove_member".to_string(), g1.clone())],
        "каждая операция — один раз"
    );
    let (code, b) = admin
        .put(
            &format!("/api/admin/directory/profiles/{}", profile_ids["Склад"]),
            profile_body("Склад", vec![&g2], stock),
        )
        .await;
    assert!(code.is_success(), "{b}");
    let feed: Vec<String> = sqlx::query_scalar(
        "SELECT c.body FROM ticket_comments c JOIN tickets t ON t.id = c.ticket_id WHERE t.number = $1",
    )
    .bind(n)
    .fetch_all(&pool)
    .await
    .unwrap();
    let feed = feed.join(
        "
",
    );
    assert!(feed.contains("«Бухгалтерия» → «Склад»"), "смена профиля в ленте: {feed}");
    assert_eq!(attr(&dir, "Сотрудников", "title").as_deref(), Some("Кладовщик"));
    assert_eq!(attr(&dir, "Сотрудников", "department").as_deref(), Some("Склад"), "подразделение нового профиля");
    assert_eq!(attr(&dir, "Сотрудников", "physicalDeliveryOfficeName").as_deref(), Some("305"));
    // Принтер кабинета — запросом доступа: согласует владелец ресурса, выдаёт робот.
    let req: Uuid = sqlx::query_scalar("SELECT id FROM access_requests WHERE scenario_step_id = $1::uuid")
        .bind(r["steps"][5]["id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    let (code, b) = eng2.post(&format!("/api/helpdesk/approvals/{req}"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    pump(&core).await;
    tick(&core).await;
    assert!(dir.members("PRN-305").contains(&emp_dn), "принтер выдан");
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "done", "{r}");

    // Перевод, когда в справочнике уже новое подразделение: прежний профиль не узнать — шаг останавливается с
    // понятной ошибкой, а не «менять нечего» (учётка осталась бы в группах прежнего профиля).
    set_department(mover, stock).await;
    let n = form_ticket(
        "transfer",
        "Перевод Переводова",
        json!({"who": mover, "profile": "Склад", "manager": boss_p, "date": today}),
    )
    .await;
    pump(&core).await;
    let r = eng1.run(n).await;
    boss.decide(&r["steps"][0], true).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    eng2.decide(&r["steps"][1], true).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "stopped", "{r}");
    let error = r["steps"][3]["error"].as_str().unwrap_or_default();
    assert!(error.contains("Прежний профиль не определить"), "{error}");
    // Исправили справочник — «Продолжить».
    set_department(mover, dept).await;
    let (code, b) = eng1.post(&format!("/api/helpdesk/scenario-runs/{}/resume", id(&r)), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "done", "{r}");
    let mover_dn = fake(&dir, "Переводов").dn();
    assert!(!dir.members("Бухгалтерия").contains(&mover_dn) && dir.members("Склад").contains(&mover_dn));

    // ================================================================ Увольнение
    // Отказ в согласовании — сценарий завершается, AD не меняется.
    let n = form_ticket("offboarding", "Увольнение Уходящего", json!({"who": leaver, "last_day": day(-1).await})).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    eng2.decide(&r["steps"][0], false).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "failed", "{r}");
    assert_eq!(fake(&dir, "Уходящий").uac & 2, 0, "учётка не тронута");
    let n = form_ticket(
        "offboarding",
        "Увольнение Сотрудникова",
        json!({"who": emp, "last_day": day(-1).await, "handover": "Начальников Борис"}),
    )
    .await;
    pump(&core).await;
    let r = eng1.run(n).await;
    eng2.decide(&r["steps"][0], true).await;
    pump(&core).await;
    // Увольнение в AD — ещё и согласованием каталога вторым человеком.
    let op: Uuid = sqlx::query_scalar(
        "SELECT id FROM directory_operations WHERE robot AND kind = 'user.offboard' AND status = 'approval'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let (code, d) = eng2.post(&format!("/api/directory/operations/{op}/decision"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::OK, "{d}");
    pump(&core).await;
    tick(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(statuses(&r)[..4], ["done", "done", "done", "waiting"], "{r}");
    let gone = fake(&dir, "Сотрудников");
    assert!(gone.dn().ends_with(&fired) && gone.uac & 2 != 0, "в архиве и отключена: {}", gone.dn());
    eng1.item_done(n, &r["steps"][3]).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    let handover: String = sqlx::query_scalar("SELECT title FROM ticket_checklist_items WHERE id = $1::uuid")
        .bind(r["steps"][4]["checklist_item_id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(handover.ends_with("Начальников Борис"), "{handover}");
    eng1.item_done(n, &r["steps"][4]).await;
    pump(&core).await;
    assert_eq!(eng1.run(n).await["status"], "done");

    // ================================================================ Временный сотрудник
    let end = day(30).await;
    let n = form_ticket(
        "temporary",
        "Подрядчик Временов",
        json!({"last_name": "Временов", "first_name": "Тимур", "profile": "Склад", "manager": boss_p,
               "start": today, "end": end}),
    )
    .await;
    pump(&core).await;
    let r = eng1.run(n).await;
    boss.decide(&r["steps"][0], true).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    eng2.decide(&r["steps"][1], true).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(statuses(&r)[..7], ["done", "done", "done", "done", "done", "done", "waiting"], "{r}");
    // Не действует со дня после последнего рабочего — с полуночи по часовому поясу Helpdesk.
    let expires: i64 = sqlx::query_scalar(
        "SELECT ((extract(epoch FROM (($1::date + 1)::timestamp AT TIME ZONE 'Europe/Moscow'))::bigint + 11644473600)
                 * 10000000)",
    )
    .bind(&end)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(fake(&dir, "Временов").account_expires, expires as u64);
    assert_eq!(attr(&dir, "Временов", "manager").as_deref(), Some(boss_dn.as_str()));
    eng1.item_done(n, &r["steps"][6]).await;
    pump(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(statuses(&r)[7..], ["done", "waiting", "pending", "pending"], "ждёт окончания работы: {r}");
    tick(&core).await;
    assert_eq!(eng1.run(n).await["steps"][8]["status"], "waiting", "раньше даты не продолжает");
    // Срок вышел, но учётку отключит сам сценарий — триггер «учётка истекла» её не трогает.
    let event = || {
        let core = core.clone();
        async move {
            sqlx::query(
                "UPDATE ad_accounts SET account_expires_at = now() - interval '1 minute' WHERE sn = 'Временов'",
            )
            .execute(&core.db)
            .await
            .unwrap();
            pult_helpdesk::triggers::tick(&core).await.unwrap()
        }
    };
    let (code, b) = admin.put("/api/admin/directory/triggers", json!({"expired": {"mode": "report"}})).await;
    assert_eq!((code, b["blocked"].clone()), (StatusCode::OK, Value::Null), "{b}");
    pult_helpdesk::triggers::tick(&core).await.unwrap();
    assert_eq!(event().await, 0, "срок поставил сценарий");
    sqlx::query("UPDATE scenario_run_steps SET wait_until = now() - interval '1 minute' WHERE id = $1::uuid")
        .bind(r["steps"][8]["id"].as_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    tick(&core).await;
    let r = eng1.run(n).await;
    assert_eq!(r["status"], "done", "{r}");
    assert_ne!(fake(&dir, "Временов").uac & 2, 0, "отключена после последнего дня");

    // ================================================================ Отказы шага «Изменить карточку»
    let (_, cats) = admin.get("/api/helpdesk/categories").await;
    let other = cats.as_array().unwrap().iter().find(|c| c["name"] == "Другое").unwrap()["id"].clone();
    // Служебная учётка Pult (в настройках — по UPN): ни карточку, ни отключение робот не делает.
    for (person, sn, why, kind) in [
        (alien_p, "Чужаков", "вне области", "ad.update"),
        (vip, "Директоров", "привилегированная", "ad.update"),
        (writer_p, "Служебный", "служебная учётка Pult", "ad.update"),
        (writer_p, "Служебный", "служебная учётка Pult", "ad.disable"),
    ] {
        let params = if kind == "ad.update" {
            json!({"person": c(json!(person)), "position": c(json!("Директор"))})
        } else {
            json!({"person": c(json!(person))})
        };
        let (code, s) = admin
            .post(
                "/api/admin/helpdesk/scenarios",
                json!({"name": format!("{kind}: {sn}"), "steps": [step(kind, params)]}),
            )
            .await;
        assert_eq!(code, StatusCode::CREATED, "{s}");
        let (code, t) =
            admin.post("/api/helpdesk/tickets", json!({"title": sn, "site_id": site, "category_id": other})).await;
        assert_eq!(code, StatusCode::CREATED, "{t}");
        let n = t["number"].as_i64().unwrap();
        let (code, b) =
            eng1.post(&format!("/api/helpdesk/tickets/{n}/scenarios"), json!({"scenario_id": id(&s)})).await;
        assert_eq!(code, StatusCode::CREATED, "{b}");
        pump(&core).await;
        let r = eng1.run(n).await;
        assert_eq!(r["status"], "stopped", "{why}: {r}");
        let error = r["steps"][0]["error"].as_str().unwrap_or_default();
        assert!(!error.is_empty(), "{why}: {r}");
        if person == writer_p {
            assert!(error.contains("служебная учётка Pult"), "{why}: {error}");
        }
        assert_eq!(attr(&dir, sn, "title"), None, "{why}: карточка не изменена");
        assert_eq!(fake(&dir, sn).uac & 2, 0, "{why}: учётка не отключена");
    }

    // ================================================================ Ожидание даты — по часовому поясу Helpdesk
    // День D — «сегодня» в UTC+14: в UTC−11 он ещё не наступил (всегда на 1–2 дня впереди).
    let d: String = sqlx::query_scalar("SELECT (now() AT TIME ZONE 'Pacific/Kiritimati')::date::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (code, wait) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Ждать D", "steps": [step("wait_date", json!({"date": c(json!(d))})),
                   step("notify", json!({"to": c(json!("requester")), "text": c(json!("D"))}))]}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{wait}");
    let timezone = |tz: &'static str| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        async move {
            let (_, mut s) = admin.get("/api/admin/helpdesk/settings").await;
            s["timezone"] = json!(tz);
            let (code, b) = admin.put("/api/admin/helpdesk/settings", s).await;
            assert_eq!(code, StatusCode::OK, "{b}");
        }
    };
    let eng1_cookies = eng1.cookies.clone();
    let start = |title: &'static str| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        let mut eng1 = Browser { app: app.clone(), cookies: eng1_cookies.clone() };
        let scenario = id(&wait);
        let body = json!({"title": title, "site_id": site, "category_id": other});
        async move {
            let (_, t) = admin.post("/api/helpdesk/tickets", body).await;
            let n = t["number"].as_i64().unwrap();
            let (code, b) =
                eng1.post(&format!("/api/helpdesk/tickets/{n}/scenarios"), json!({"scenario_id": scenario})).await;
            assert_eq!(code, StatusCode::CREATED, "{b}");
            n
        }
    };
    timezone("Pacific/Pago_Pago").await;
    let early = start("Рано").await;
    pump(&core).await;
    tick(&core).await;
    let r = eng1.run(early).await;
    assert_eq!(statuses(&r), ["waiting", "pending"], "раньше полуночи D по часовому поясу Helpdesk не продолжает: {r}");
    let midnight: bool = sqlx::query_scalar(
        "SELECT wait_until = $1::date::timestamp AT TIME ZONE 'Pacific/Pago_Pago' AND wait_until > now()
           FROM scenario_run_steps WHERE id = $2::uuid",
    )
    .bind(&d)
    .bind(r["steps"][0]["id"].as_str().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(midnight, "полночь D в часовом поясе Helpdesk: {r}");
    timezone("Pacific/Kiritimati").await;
    let on_time = start("В срок").await;
    pump(&core).await;
    let r = eng1.run(on_time).await;
    assert_eq!(r["status"], "done", "в часовом поясе Helpdesk D уже наступил: {r}");
    // Дата наступила и для первого запуска — проход сценариев продолжает его.
    sqlx::query("UPDATE scenario_run_steps SET wait_until = now() - interval '1 minute' WHERE id = $1::uuid")
        .bind(eng1.run(early).await["steps"][0]["id"].as_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    tick(&core).await;
    assert_eq!(eng1.run(early).await["status"], "done");
}

/// Мастер переводит поставку на язык установки (и название с пометкой «(Pult)»); повторная поставка
/// сценарий с тем же кодом пропускает.
#[tokio::test]
async fn typical_translation_and_rerun() {
    let Some(pool) = db("_l10n").await else { return };
    let counts = || {
        let pool = pool.clone();
        async move {
            let n: (i64, i64) =
                sqlx::query_as("SELECT (SELECT count(*) FROM scenarios), (SELECT count(*) FROM ticket_categories)")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            n
        }
    };
    let before = counts().await;
    // Тело поставки — в отдельном соединении (функции pg_temp — свои у каждого сеанса).
    let sql = include_str!("../../../migrations/20261210000000_typical_scenarios.sql");
    let body = &sql[sql.find("CREATE FUNCTION pg_temp.t").unwrap()..];
    let mut conn = PgConnection::connect_with(&pool.connect_options()).await.unwrap();
    sqlx::raw_sql(body).execute(&mut conn).await.unwrap();
    assert_eq!(counts().await, before, "сценарии с кодом уже есть — повторная поставка ничего не добавила");

    // Название было занято при установке — с пометкой.
    sqlx::query("UPDATE scenarios SET name = name || ' (Pult)' WHERE code = 'onboarding'")
        .execute(&pool)
        .await
        .unwrap();
    let names = || {
        let pool = pool.clone();
        async move {
            let n: Vec<(String, String, String, String, String)> = sqlx::query_as(
                "SELECT c.code, c.name, k.name, v.steps->0->>'title', coalesce(v.steps->0->'params'->'text'->>'value', '')
                   FROM scenarios c JOIN ticket_categories k ON k.id = c.category_id
                   JOIN scenario_versions v ON v.scenario_id = c.id AND v.version = c.version
                  WHERE c.code IS NOT NULL ORDER BY c.code",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            n
        }
    };
    let localize = |lang: Lang| {
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            pult_helpdesk::starter::localize(&mut tx, lang).await.unwrap();
            tx.commit().await.unwrap();
        }
    };
    localize(Lang::En).await;
    let en = names().await;
    let get = |rows: &[(String, String, String, String, String)], code: &str| {
        rows.iter().find(|r| r.0 == code).cloned().unwrap()
    };
    assert_eq!(get(&en, "onboarding").1, "Employee onboarding (Pult)", "{en:?}");
    let transfer = get(&en, "transfer");
    assert_eq!(
        (transfer.1.as_str(), transfer.2.as_str(), transfer.3.as_str()),
        ("Employee transfer", "Employee transfer", "Manager approval")
    );
    assert!(
        transfer.4.starts_with("Transfer: {{field.who}}") && transfer.4.contains("{{field.profile}}"),
        "{}",
        transfer.4
    );
    let form: Value = sqlx::query_scalar(
        "SELECT k.form_schema FROM ticket_categories k JOIN scenarios c ON c.category_id = k.id WHERE c.code = 'transfer'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(form[0]["label"], "Employee", "{form}");
    localize(Lang::Zh).await;
    let zh = names().await;
    assert_eq!(get(&zh, "onboarding").1, "员工入职 (Pult)", "{zh:?}");
    assert!(get(&zh, "offboarding").4.contains("{{field.who}}"), "{zh:?}");
    localize(Lang::Ru).await;
    let ru = names().await;
    assert_eq!(get(&ru, "onboarding").1, "Приём сотрудника (Pult)", "{ru:?}");
    assert_eq!(get(&ru, "temporary").3, "Согласование руководителя", "{ru:?}");
}
