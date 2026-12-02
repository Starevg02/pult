//! Сценарии робота, этап Р2 (ADR-0008), на настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.
//!
//! Многошаговый сценарий до конца (создать учётку, пункт «Выдать ПК и пароль» с паролем один раз, группы,
//! согласование второго инженера, уведомление, решение заявки); ошибка → остановка → «Продолжить» без повтора
//! сделанного; повторная доставка задачи шага; отмена; «Остановить робота»; массовый шаг; запуск шаблоном,
//! формой каталога услуг (поля формы — параметры) и правилом; робот не делает того, чего не может запустивший.
//! Ревью безопасности: цель из формы — только после согласования, сотрудник формы существует; выдача доступа
//! всегда через владельца, свою учётку робот не меняет; самосогласование; пароль; повторный автозапуск;
//! «Остановить» и лимиты по операциям и на весь запуск; зависший шаг и даты вне диапазона; сброс ресурса; пустой
//! срок; отмена снимает операции AD; отказ владельца снимает остальные запросы шага.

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
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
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

async fn db() -> Option<PgPool> {
    let Ok(url) = std::env::var("PULT_TEST_DATABASE_URL") else {
        assert!(std::env::var("CI").is_err(), "в CI нужен PULT_TEST_DATABASE_URL");
        eprintln!("PULT_TEST_DATABASE_URL не задан — интеграционный тест пропущен");
        return None;
    };
    let name = format!("pult_scenarios_{}", std::process::id());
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

/// Очередь задач — так же, как её разбирает сервер: проход сценариев, шаги, операции каталога.
async fn pump(core: &Core) -> usize {
    let kinds: Vec<String> = [
        pult_helpdesk::scenario::JOB,
        pult_helpdesk::scenario::STEP_JOB,
        pult_directory::JOB,
        pult_helpdesk::robot::JOB,
    ]
    .map(String::from)
    .into();
    let mut n = 0;
    for _ in 0..200 {
        let jobs = pult_jobs::claim(&core.db, "test", Some(&kinds), 20, Duration::from_secs(60)).await.unwrap();
        if jobs.is_empty() {
            return n;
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
            n += 1;
        }
    }
    panic!("очередь не опустела");
}

fn c(v: Value) -> Value {
    json!({"from": "const", "value": v})
}

fn field(key: &str) -> Value {
    json!({"from": "field", "key": key})
}

fn step(kind: &str, title: &str, params: Value) -> Value {
    json!({"kind": kind, "title": title, "params": params})
}

/// Первый запуск сценария в заявке.
async fn run(b: &mut Browser, n: i64) -> Value {
    runs(b, n).await.remove(0)
}

/// Запуски сценариев заявки глазами инженера.
async fn runs(b: &mut Browser, n: i64) -> Vec<Value> {
    let (code, r) = b.get(&format!("/api/helpdesk/tickets/{n}/scenarios")).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    r.as_array().unwrap().clone()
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

async fn ops_like(pool: &PgPool, pattern: String) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM directory_operations WHERE idempotency_key LIKE $1")
        .bind(pattern)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn statuses(run: &Value) -> Vec<String> {
    run["steps"].as_array().unwrap().iter().map(|s| s["status"].as_str().unwrap().to_string()).collect()
}

#[test]
fn scenarios_acceptance() {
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

    let new_ou = format!("OU=New,OU=Staff,{BASE_DN}");
    let dir = Directory::new(vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("eng2", "Инженеров", "Второй", 3),
        FakeUser::person("eng3", "Стажёров", "Третий", 4),
        FakeUser::person("emp", "Сотрудников", "Иван", 5),
    ]);
    dir.add_ou(&new_ou);
    for g in ["Бухгалтерия", "Склад", "Кадры", "Архив", "Отчёты", "Касса"] {
        dir.add_group(g, &[]);
    }
    let [g1, g2, g3, g4, g5, g6] =
        ["Бухгалтерия", "Склад", "Кадры", "Архив", "Отчёты", "Касса"].map(Directory::group_dn);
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
            files_dir: std::env::temp_dir().join(format!("pult-scenarios-{}", std::process::id())),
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
    let mut eng3 = Browser::login(&app, "eng3").await;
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
    let (u1, u2, u3) = (one(USER, "eng1").await, one(USER, "eng2").await, one(USER, "eng3").await);
    let emp = one(PERSON, "emp").await;
    let emp_dn: String =
        sqlx::query_scalar("SELECT a.dn FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id WHERE p.id = $1")
            .bind(emp)
            .fetch_one(&pool)
            .await
            .unwrap();

    // Права AD — у отдельной роли: eng1 и eng2 её имеют, eng3 — нет.
    const AD: [&str; 5] = [
        "directory.group.add_member",
        "directory.group.remove_member",
        "directory.user.enable",
        "directory.user.create",
        "directory.account.view",
    ];
    sqlx::query("INSERT INTO roles (code, name) VALUES ('ad_ops', 'Операции AD')").execute(&pool).await.unwrap();
    let (code, b) = admin.put("/api/admin/roles/ad_ops/permissions", json!({"permissions": AD})).await;
    assert!(code.is_success(), "{b}");
    for (u, roles) in
        [(u1, json!(["engineer", "ad_ops"])), (u2, json!(["engineer", "ad_ops"])), (u3, json!(["engineer"]))]
    {
        let (code, b) = admin.put(&format!("/api/admin/users/{u}/roles"), json!({"roles": roles})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
    // Роли «Робот» — то же самое (создание учётки ей по умолчанию не выдано).
    sqlx::query(
        "INSERT INTO role_permissions (role_id, permission) SELECT r.id, p FROM roles r, unnest($1::text[]) p
          WHERE r.code = 'robot' ON CONFLICT DO NOTHING",
    )
    .bind(AD.to_vec())
    .execute(&pool)
    .await
    .unwrap();
    let (code, cfg) = admin
        .put(
            "/api/admin/directory",
            json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS,
                   "user_ous": [format!("OU=Users,{BASE_DN}")], "groups": [g1, g2, g3],
                   "create_ous": [new_ou], "create_requires_approval": false, "require_ticket": true}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    let (code, profile) = admin
        .post(
            "/api/admin/directory/profiles",
            json!({"name": "Бухгалтерия", "ou": new_ou, "groups": [g1], "upn_suffix": "pult.test"}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{profile}");
    let profile = id(&profile);
    let (code, r) = admin
        .put("/api/admin/helpdesk/access/robot", json!({"auto_grant": false, "max_per_hour": 100, "mass_threshold": 2}))
        .await;
    assert_eq!(code, StatusCode::OK, "{r}");

    let (_, site) =
        admin.post("/api/admin/sites", json!({"name": "Офис А", "timezone": "Europe/Moscow", "is_active": true})).await;
    let site = id(&site);
    let (code, r) =
        admin.put(&format!("/api/admin/sites/{site}/engineers"), json!({"l1": [u1, u2, u3], "l2": []})).await;
    assert!(code.is_success(), "{r}");
    let (_, cats) = admin.get("/api/helpdesk/categories").await;
    let other = cats.as_array().unwrap().iter().find(|c| c["name"] == "Другое").unwrap()["id"].clone();
    let admin_cookies = admin.cookies.clone();
    let ticket = |title: &'static str| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        let body = json!({"title": title, "site_id": site, "category_id": other});
        async move {
            let (code, t) = admin.post("/api/helpdesk/tickets", body).await;
            assert_eq!(code, StatusCode::CREATED, "{t}");
            t["number"].as_i64().unwrap()
        }
    };
    let scenario = |body: Value| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        async move {
            let (code, s) = admin.post("/api/admin/helpdesk/scenarios", body).await;
            assert_eq!(code, StatusCode::CREATED, "{s}");
            id(&s)
        }
    };

    // --- Настройка: право, проверка шагов, каталог для редактора ---
    let (code, e) = eng1.get("/api/admin/helpdesk/scenarios").await;
    assert_eq!(code, StatusCode::FORBIDDEN, "сценарии настраивает helpdesk.scenario.manage: {e}");
    let (code, e) = admin
        .post("/api/admin/helpdesk/scenarios", json!({"name": "Плохой", "steps": [step("ad.format", "", json!({}))]}))
        .await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_scenario")), "{e}");
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Плохой", "steps": [step("ad.enable", "", json!({"person": c(json!("x"))}))]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "тип параметра: {e}");
    let missing = Uuid::now_v7().to_string();
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Плохой", "steps": [step("ad.create_user", "", json!({
                "last_name": c(json!("А")), "first_name": c(json!("Б")), "profile": c(json!(missing))}))]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "профиль из шага должен существовать: {e}");
    // Сотрудник шага AD из заявки без согласования раньше — нельзя: заявитель выбирал бы, чью учётку менять.
    let requester = json!({"from": "ticket", "key": "requester"});
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Плохой", "steps": [step("ad.enable", "", json!({"person": requester.clone()}))]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "цель из заявки без согласования: {e}");
    assert!(e["message"].as_str().unwrap_or_default().contains("Согласование"), "{e}");
    // Выдача доступа без согласования владельца больше не задаётся.
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Плохой", "steps": [step("access.grant", "", json!({"person": c(json!(emp)),
                "resources": c(json!([missing])), "approval": c(json!("none"))}))]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "approval: none: {e}");
    // Руководитель-согласующий и получатели — только значения.
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Плохой", "steps": [step("approval", "", json!({"approver": c(json!("manager")),
                "manager": requester.clone()}))]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "руководитель из заявки: {e}");
    let (code, cat) = admin.get("/api/admin/helpdesk/scenarios/catalog").await;
    assert_eq!(code, StatusCode::OK, "{cat}");
    assert_eq!(cat["kinds"].as_array().unwrap().len(), 20, "{cat}");
    assert_eq!(cat["mass_threshold"], 2);
    assert!(cat["profiles"].to_string().contains("Бухгалтерия"), "{cat}");

    // --- Многошаговый сценарий до конца ---
    let onboarding = scenario(json!({"name": "Выход на работу", "steps": [
        step("ad.create_user", "Создать учётку", json!({"last_name": c(json!("Петров")), "first_name": c(json!("Пётр")),
                                                         "profile": c(json!(profile))})),
        step("checklist", "Выдать ПК и пароль", json!({"title": c(json!("Выдать ПК и пароль по заявке {{ticket.number}}")),
                                                       "password": c(json!(true))})),
        step("ad.add_groups", "Группы", json!({"person": c(json!(emp)), "groups": c(json!([g2]))})),
        step("approval", "Проверка", json!({"approver": c(json!("engineer"))})),
        step("notify", "Сообщить", json!({"to": c(json!("requester")), "text": c(json!("Готово: {{ticket.title}}"))})),
        step("resolve", "", json!({})),
    ]}))
    .await;
    let n1 = ticket("Выход Петрова").await;
    let (code, b) = admin.post(&format!("/api/helpdesk/tickets/{n1}/assign"), json!({"assignee_id": u1})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    // Предпросмотр: ничего не пишет.
    let (code, pv) =
        eng1.post("/api/helpdesk/scenarios/preview", json!({"ticket_number": n1, "scenario_id": onboarding})).await;
    assert_eq!(code, StatusCode::OK, "{pv}");
    assert_eq!(pv.as_array().unwrap().len(), 6);
    assert!(pv[0]["summary"].to_string().contains("p.petrov"), "логин новой учётки: {pv}");
    assert!(pv[0]["warnings"].as_array().unwrap().is_empty(), "{pv}");
    assert!(pv[1]["summary"].to_string().contains(&format!("по заявке {n1}")), "подстановка: {pv}");
    assert_eq!(ops_like(&pool, "robot:scn:%".into()).await, 0, "предпросмотр не пишет");

    let (code, list) =
        eng1.post(&format!("/api/helpdesk/tickets/{n1}/scenarios"), json!({"scenario_id": onboarding})).await;
    assert_eq!(code, StatusCode::CREATED, "{list}");
    let (code, e) =
        eng1.post(&format!("/api/helpdesk/tickets/{n1}/scenarios"), json!({"scenario_id": onboarding})).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("scenario_running")), "{e}");
    let adds = dc.stats.adds.load(Ordering::Relaxed);
    pump(&core).await;
    let r = &run(&mut eng1, n1).await;
    assert_eq!(r["status"], "waiting", "ждёт пункта чек-листа: {r}");
    assert_eq!(r["source"], "manual");
    assert_eq!(statuses(r)[..3], ["done", "waiting", "pending"], "{r}");
    assert_eq!(dc.stats.adds.load(Ordering::Relaxed), adds + 1, "учётка создана один раз");
    let pass_step = r["steps"][1]["id"].as_str().unwrap().to_string();
    let item = r["steps"][1]["checklist_item_id"].as_str().unwrap().to_string();
    assert_eq!(r["steps"][1]["password"], true, "исполнитель пункта видит кнопку пароля: {r}");
    let jobs_busy: i64 =
        sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = $1 AND status IN ('queued', 'running')")
            .bind(pult_helpdesk::scenario::STEP_JOB)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(jobs_busy, 0, "ожидание не держит задачу");
    // Пароль робота хранится дольше суток: пункт «Выдать ПК и пароль» бывает в день выхода.
    let create_key = format!("robot:scn:{}:0:0", r["steps"][0]["id"].as_str().unwrap());
    sqlx::query("UPDATE directory_operations SET finished_at = now() - interval '2 days' WHERE idempotency_key = $1")
        .bind(&create_key)
        .execute(&pool)
        .await
        .unwrap();
    pult_directory::ops::prune_secrets(&pool).await.unwrap();
    // Пароль — один раз и только исполнителю пункта.
    let (code, e) = eng2.post(&format!("/api/helpdesk/scenario-steps/{pass_step}/password"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, p) = eng1.post(&format!("/api/helpdesk/scenario-steps/{pass_step}/password"), json!({})).await;
    assert_eq!(code, StatusCode::OK, "{p}");
    assert!(p["password"].as_str().is_some_and(|s| !s.is_empty()), "{p}");
    let (code, _) = eng1.post(&format!("/api/helpdesk/scenario-steps/{pass_step}/password"), json!({})).await;
    assert_eq!(code, StatusCode::GONE, "второй раз пароль не показывается");
    // Пароль удалён по сроку, не показанным: пункт говорит, что сбросить вручную.
    sqlx::query("UPDATE directory_operations SET secret_shown_at = NULL WHERE idempotency_key = $1")
        .bind(&create_key)
        .execute(&pool)
        .await
        .unwrap();
    let r = &run(&mut eng1, n1).await;
    assert_eq!(
        (r["steps"][1]["password"].as_bool(), r["steps"][1]["password_expired"].as_bool()),
        (Some(false), Some(true)),
        "{r}"
    );
    let (code, b) = eng1.put(&format!("/api/helpdesk/tickets/{n1}/checklist/{item}"), json!({"done": true})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    // Пункт выполнен — пароля нет и у исполнителя.
    let (code, e) = eng1.post(&format!("/api/helpdesk/scenario-steps/{pass_step}/password"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    pump(&core).await;
    let r = &run(&mut eng1, n1).await;
    assert_eq!(statuses(r)[..4], ["done", "done", "done", "waiting"], "ждёт согласования: {r}");
    assert!(dir.members("Склад").contains(&emp_dn), "робот добавил в группу");
    let approval = r["steps"][3]["id"].as_str().unwrap().to_string();
    let (code, e) =
        eng1.post(&format!("/api/helpdesk/scenario-steps/{approval}/decide"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "запустивший сам не согласует: {e}");
    let (code, list) = eng2.get("/api/helpdesk/scenario-approvals").await;
    assert_eq!(code, StatusCode::OK, "{list}");
    assert!(list.as_array().unwrap().iter().any(|a| a["step_id"] == approval.as_str()), "{list}");
    let (code, list) = eng1.get("/api/helpdesk/scenario-approvals").await;
    assert!(code.is_success() && !list.to_string().contains(&approval), "{list}");
    let (code, pv) = eng2.get(&format!("/api/helpdesk/scenario-runs/{}/preview", r["id"].as_str().unwrap())).await;
    assert_eq!(code, StatusCode::OK, "согласующий видит предпросмотр: {pv}");
    let (code, b) = eng2
        .post(&format!("/api/helpdesk/scenario-steps/{approval}/decide"), json!({"approve": true, "comment": "Ок"}))
        .await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n1).await;
    assert_eq!(r["status"], "done", "{r}");
    assert!(statuses(r).iter().all(|s| s == "done"), "{r}");
    let (_, t) = eng1.get(&format!("/api/helpdesk/tickets/{n1}")).await;
    assert_eq!(t["ticket"]["status"], "resolved", "робот решил заявку: {t}");
    let feed = comments(&pool, n1).await.join("\n");
    for want in
        ["Запущен сценарий «Выход на работу»", "учётка p.petrov создана", "согласовал Инженеров Второй", "выполнен"]
    {
        assert!(feed.contains(want), "в ленте нет «{want}»: {feed}");
    }
    assert!(!feed.contains(p["password"].as_str().unwrap()), "пароль не попадает в ленту");
    let on_behalf: Option<Uuid> = sqlx::query_scalar(
        "SELECT on_behalf_of FROM directory_operations WHERE idempotency_key LIKE 'robot:scn:%' AND kind = 'group.add_member'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(on_behalf, Some(u1), "операция робота — от имени запустившего");

    // --- Повторная доставка задачи шага ничего не повторяет ---
    let (modifies, ops) = (dc.stats.modifies.load(Ordering::Relaxed), ops_like(&pool, "robot:scn:%".into()).await);
    let feed_len = comments(&pool, n1).await.len();
    for s in r["steps"].as_array().unwrap() {
        let payload = json!({"step": s["id"], "attempt": s["attempt"]});
        pult_helpdesk::scenario::run_job(&core, &payload, false).await.unwrap();
        pult_helpdesk::scenario::run_job(&core, &json!({"check": s["id"]}), false).await.unwrap();
    }
    pump(&core).await;
    assert_eq!(dc.stats.modifies.load(Ordering::Relaxed), modifies);
    assert_eq!(ops_like(&pool, "robot:scn:%".into()).await, ops);
    assert_eq!(comments(&pool, n1).await.len(), feed_len);

    // --- Ошибка → остановка → «Продолжить» без повтора сделанного ---
    let groups = scenario(json!({"name": "Группы склада", "steps": [
        step("ad.add_groups", "Группы", json!({"person": c(json!(emp)), "groups": c(json!([g3, g4]))})),
    ]}))
    .await;
    let n2 = ticket("Доступ к архиву").await;
    let (code, b) = eng1.post(&format!("/api/helpdesk/tickets/{n2}/scenarios"), json!({"scenario_id": groups})).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n2).await;
    assert_eq!(r["status"], "stopped", "группа вне разрешённых — остановка: {r}");
    let run2 = r["id"].as_str().unwrap().to_string();
    let step2 = r["steps"][0]["id"].as_str().unwrap().to_string();
    assert!(dir.members("Кадры").contains(&emp_dn), "первая группа добавлена");
    let feed = comments(&pool, n2).await.join("\n");
    assert!(feed.contains("остановлен") && feed.contains("Не сделано: 1 «Группы»"), "{feed}");
    let (code, cfg) = admin
        .put(
            "/api/admin/directory",
            json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS,
                   "user_ous": [format!("OU=Users,{BASE_DN}")], "groups": [g1, g2, g3, g4],
                   "create_ous": [new_ou], "create_requires_approval": false, "require_ticket": true}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    let (code, b) = eng2.post(&format!("/api/helpdesk/scenario-runs/{run2}/resume"), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n2).await;
    assert_eq!(r["status"], "done", "{r}");
    assert_eq!(r["acting_user_name"], "Инженеров Второй", "дальше — от имени нажавшего «Продолжить»: {r}");
    assert!(dir.members("Архив").contains(&emp_dn));
    assert_eq!(ops_like(&pool, format!("robot:scn:{step2}:0:%")).await, 1, "сделанная операция не повторялась");
    let (code, e) = eng2.post(&format!("/api/helpdesk/scenario-runs/{run2}/resume"), json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{e}");

    // --- Робот не делает того, чего не может запустивший ---
    let disable = scenario(json!({"name": "Отключить", "steps": [
        step("ad.disable", "Отключить учётку", json!({"person": c(json!(emp))})),
    ]}))
    .await;
    let n3 = ticket("Увольнение не моё").await;
    let (code, pv) =
        eng3.post("/api/helpdesk/scenarios/preview", json!({"ticket_number": n3, "scenario_id": disable})).await;
    assert_eq!(code, StatusCode::OK, "{pv}");
    assert!(pv[0]["warnings"].to_string().contains("directory.user.enable"), "предупреждение заранее: {pv}");
    let (code, b) = eng3.post(&format!("/api/helpdesk/tickets/{n3}/scenarios"), json!({"scenario_id": disable})).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    pump(&core).await;
    let r = &run(&mut eng3, n3).await;
    assert_eq!(r["status"], "stopped", "{r}");
    assert!(r["error"].as_str().unwrap().starts_with("Отказано"), "{r}");
    assert_eq!(ops_like(&pool, format!("robot:scn:{}:%", r["steps"][0]["id"].as_str().unwrap())).await, 0);
    // Роли «Робот» не выдано право — предупреждение в предпросмотре и тоже отказ.
    let flags =
        json!([step("ad.account_expires", "Срок", json!({"person": c(json!(emp)), "date": c(json!("2027-01-31"))}))]);
    let (code, pv) = admin
        .post("/api/helpdesk/scenarios/preview", json!({"ticket_number": n3, "steps": flags, "category_id": null}))
        .await;
    assert_eq!(code, StatusCode::OK, "{pv}");
    assert!(pv[0]["warnings"].to_string().contains("Роли «Робот» не выдано право"), "{pv}");
    // Отмена: шаги отменены, повторная отмена — ошибка.
    let run3 = r["id"].as_str().unwrap();
    let (code, b) = eng3.post(&format!("/api/helpdesk/scenario-runs/{run3}/cancel"), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    let r = &run(&mut eng3, n3).await;
    assert_eq!((r["status"].as_str(), statuses(r)), (Some("cancelled"), vec!["cancelled".to_string()]), "{r}");
    let (code, _) = eng3.post(&format!("/api/helpdesk/scenario-runs/{run3}/cancel"), json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    // --- Ожидание даты и отмена ожидающего сценария ---
    let wait = scenario(json!({"name": "Через три дня", "steps": [
        step("wait_date", "", json!({"offset_days": c(json!(3))})),
        step("ad.remove_groups", "", json!({"person": c(json!(emp)), "groups": c(json!([g4]))})),
    ]}))
    .await;
    let n4 = ticket("Временный доступ").await;
    let (code, b) = eng1.post(&format!("/api/helpdesk/tickets/{n4}/scenarios"), json!({"scenario_id": wait})).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n4).await;
    assert_eq!((r["status"].as_str(), r["steps"][0]["status"].as_str()), (Some("waiting"), Some("waiting")), "{r}");
    assert!(r["steps"][0]["wait_until"].is_string(), "{r}");
    let (code, b) =
        eng1.post(&format!("/api/helpdesk/scenario-runs/{}/cancel", r["id"].as_str().unwrap()), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    sqlx::query("UPDATE scenario_run_steps SET wait_until = now() - interval '1 day' WHERE run_id = $1::uuid")
        .bind(r["id"].as_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    pult_helpdesk::scenario::tick(&core).await.unwrap();
    pump(&core).await;
    let r = &run(&mut eng1, n4).await;
    assert_eq!(statuses(r), ["cancelled", "cancelled"], "отменённое не продолжается: {r}");
    assert!(dir.members("Архив").contains(&emp_dn));

    // --- «Остановить робота» замораживает очередь сценариев ---
    let (code, b) = admin.post("/api/admin/helpdesk/access/robot/stop", json!({})).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    let remove = scenario(json!({"name": "Убрать из архива", "steps": [
        step("ad.remove_groups", "", json!({"person": c(json!(emp)), "groups": c(json!([g4]))})),
    ]}))
    .await;
    let n5 = ticket("Убрать доступ").await;
    let (code, b) = eng1.post(&format!("/api/helpdesk/tickets/{n5}/scenarios"), json!({"scenario_id": remove})).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    pump(&core).await;
    assert_eq!(pult_helpdesk::scenario::tick(&core).await.unwrap(), 0);
    let r = &run(&mut eng1, n5).await;
    assert_eq!(statuses(r), ["queued"], "робот остановлен — шаг ждёт: {r}");
    assert!(dir.members("Архив").contains(&emp_dn));
    let (code, b) = admin.post("/api/admin/helpdesk/access/robot/start", json!({})).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    pult_helpdesk::scenario::tick(&core).await.unwrap();
    pump(&core).await;
    let r = &run(&mut eng1, n5).await;
    assert_eq!(r["status"], "done", "{r}");
    assert!(!dir.members("Архив").contains(&emp_dn));

    // --- Массовый шаг: больше порога — отдельное согласование ---
    let mass = scenario(json!({"name": "Много групп", "steps": [
        step("ad.add_groups", "", json!({"person": c(json!(emp)), "groups": c(json!([g1, g2, g4]))})),
    ]}))
    .await;
    let n6 = ticket("Много групп").await;
    let (code, pv) =
        eng1.post("/api/helpdesk/scenarios/preview", json!({"ticket_number": n6, "scenario_id": mass})).await;
    assert_eq!(
        (code, pv[0]["mass"].as_bool(), pv[0]["objects"].as_u64()),
        (StatusCode::OK, Some(true), Some(3)),
        "{pv}"
    );
    let (code, b) = eng1.post(&format!("/api/helpdesk/tickets/{n6}/scenarios"), json!({"scenario_id": mass})).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n6).await;
    let s = &r["steps"][0];
    assert_eq!((s["status"].as_str(), s["approver_kind"].as_str()), (Some("waiting"), Some("mass")), "{r}");
    assert_eq!(
        ops_like(&pool, format!("robot:scn:{}:%", s["id"].as_str().unwrap())).await,
        0,
        "до согласования — ничего"
    );
    let (code, b) = eng2
        .post(&format!("/api/helpdesk/scenario-steps/{}/decide", s["id"].as_str().unwrap()), json!({"approve": true}))
        .await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n6).await;
    assert_eq!(r["status"], "done", "{r}");
    assert!(dir.members("Архив").contains(&emp_dn));

    // --- Запуск шаблоном (от имени автора версии) ---
    let short = scenario(json!({"name": "Короткий", "steps": [
        step("ad.remove_groups", "", json!({"person": c(json!(emp)), "groups": c(json!([g4]))})),
        step("notify", "", json!({"to": c(json!("assignee")), "text": c(json!("Сценарий {{scenario}} готов"))})),
    ]}))
    .await;
    let (code, e) = eng1
        .post(
            "/api/admin/helpdesk/templates",
            json!({"name": "Т", "title": "Т", "audience": "engineers", "category_id": other, "scenario_id": short}),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, tpl) = admin
        .post(
            "/api/admin/helpdesk/templates",
            json!({"name": "Короткий", "title": "По шаблону", "audience": "engineers", "category_id": other,
                   "scenario_id": short}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{tpl}");
    let (code, t) = admin
        .post(
            "/api/helpdesk/tickets",
            json!({"title": "", "site_id": site, "category_id": other, "template_id": id(&tpl)}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    let n7 = t["number"].as_i64().unwrap();
    pump(&core).await;
    let r = &run(&mut eng1, n7).await;
    assert_eq!((r["source"].as_str(), r["status"].as_str()), (Some("template"), Some("done")), "{r}");
    assert_eq!(r["acting_user_name"], "Админов Адам", "{r}");
    assert!(!dir.members("Архив").contains(&emp_dn));

    // --- Запуск формой каталога услуг: поля формы — параметры шагов ---
    let (code, form_cat) = admin
        .post(
            "/api/admin/helpdesk/categories",
            json!({"name": "Выход сотрудника", "kind": "request", "default_priority": "normal", "is_active": true,
                   "sort": 5, "form_schema": [
                       {"key": "who", "label": "Сотрудник", "type": "person", "required": true},
                       {"key": "start", "label": "Дата выхода", "type": "date", "required": true}]}),
        )
        .await;
    assert!(code.is_success(), "{form_cat}");
    let form_cat = id(&form_cat);
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Плохая форма", "category_id": form_cat, "steps": [
                step("wait_date", "", json!({"date": field("who")}))]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "сотрудник не подходит дате: {e}");
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Без согласования", "category_id": form_cat, "steps": [
                step("ad.add_groups", "", json!({"person": field("who"), "groups": c(json!([g1]))}))]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "сотрудник из формы — только после согласования: {e}");
    let by_form = scenario(json!({"name": "По форме", "category_id": form_cat, "steps": [
        step("wait_date", "До выхода", json!({"date": field("start")})),
        step("approval", "Проверка", json!({"approver": c(json!("engineer"))})),
        step("ad.add_groups", "", json!({"person": field("who"), "groups": c(json!([g1]))})),
    ]}))
    .await;
    let (_, cats) = admin.get("/api/helpdesk/categories?all=true").await;
    let mut cat_body = cats.as_array().unwrap().iter().find(|c| c["id"] == form_cat.as_str()).unwrap().clone();
    cat_body["scenario_id"] = json!(by_form);
    let (code, b) = admin.put(&format!("/api/admin/helpdesk/categories/{form_cat}"), cat_body).await;
    assert!(code.is_success(), "{b}");
    // Через день по UTC: вечером «завтра» по UTC в часовом поясе Helpdesk (Europe/Moscow) уже наступило.
    let tomorrow = (time::OffsetDateTime::now_utc() + time::Duration::days(2)).date().to_string();
    // Сотрудник формы — из справочника и не в архиве.
    let archived: Uuid = sqlx::query_scalar(
        "INSERT INTO persons (last_name, first_name, source, is_archived, archived_at, archived_reason)
         VALUES ('Архивов', 'Ушедший', 'manual', true, now(), 'manual') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for who in [Uuid::now_v7(), archived] {
        let (code, e) = admin
            .post(
                "/api/helpdesk/tickets",
                json!({"title": "Выход", "site_id": site, "category_id": form_cat,
                       "form_answers": {"who": who, "start": tomorrow}}),
            )
            .await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{e}");
    }
    let (code, t) = admin
        .post(
            "/api/helpdesk/tickets",
            json!({"title": "Выход Сидорова", "site_id": site, "category_id": form_cat,
                   "form_answers": {"who": emp, "start": tomorrow}}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    let n8 = t["number"].as_i64().unwrap();
    pump(&core).await;
    let r = &run(&mut eng1, n8).await;
    assert_eq!((r["source"].as_str(), r["status"].as_str()), (Some("form"), Some("waiting")), "{r}");
    // Полночь даты из формы — в часовом поясе Helpdesk (по умолчанию Europe/Moscow), не UTC.
    let midnight: bool = sqlx::query_scalar(
        "SELECT wait_until = $1::date::timestamp AT TIME ZONE 'Europe/Moscow' FROM scenario_run_steps WHERE id = $2::uuid",
    )
    .bind(&tomorrow)
    .bind(r["steps"][0]["id"].as_str().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(midnight, "{r}");
    sqlx::query("UPDATE scenario_run_steps SET wait_until = now() - interval '1 minute' WHERE run_id = $1::uuid")
        .bind(r["id"].as_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    pult_helpdesk::scenario::tick(&core).await.unwrap();
    pump(&core).await;
    let r = &run(&mut eng1, n8).await;
    assert_eq!(statuses(r), ["done", "waiting", "pending"], "дата наступила — согласование: {r}");
    let (code, b) = eng1
        .post(
            &format!("/api/helpdesk/scenario-steps/{}/decide", r["steps"][1]["id"].as_str().unwrap()),
            json!({"approve": true}),
        )
        .await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n8).await;
    assert_eq!(r["status"], "done", "{r}");
    // В карточке — ФИО сотрудника из формы, а не id.
    let (_, t) = eng1.get(&format!("/api/helpdesk/tickets/{n8}")).await;
    assert_eq!(t["people"][emp.to_string()], "Сотрудников Иван", "{t}");

    // --- Запуск правилом ---
    let (code, e) = eng1
        .post(
            "/api/admin/helpdesk/rules",
            json!({"name": "x", "trigger": "created", "actions": [{"type": "run_scenario", "value": short}]}),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, e) = admin
        .post(
            "/api/admin/helpdesk/rules",
            json!({"name": "x", "trigger": "updated", "actions": [{"type": "run_scenario", "value": short}]}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "сценарий — только правилом на создание: {e}");
    let (code, b) = admin
        .post(
            "/api/admin/helpdesk/rules",
            json!({"name": "Увольнение — сценарий", "trigger": "created",
                   "conditions": [{"field": "title", "op": "contains", "value": "увольнение"}],
                   "actions": [{"type": "run_scenario", "value": short}]}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    let n9 = ticket("Увольнение Сидорова").await;
    pump(&core).await;
    let r = runs(&mut eng1, n9).await;
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!((r[0]["source"].as_str(), r[0]["status"].as_str()), (Some("rule"), Some("done")), "{r:?}");

    // --- Версии: изменённые шаги — новая версия, прежние запуски — на своей ---
    let (code, s) = admin
        .put(
            &format!("/api/admin/helpdesk/scenarios/{short}"),
            json!({"name": "Короткий", "steps": [step("notify", "", json!({"to": c(json!("requester")),
                                                                          "text": c(json!("Только сообщение"))}))]}),
        )
        .await;
    assert_eq!((code, s["version"].as_i64()), (StatusCode::OK, Some(2)), "{s}");
    let r = &run(&mut eng1, n9).await;
    assert_eq!((r["version"].as_i64(), r["steps"].as_array().unwrap().len()), (Some(1), 2), "{r}");
    let (code, e) = admin.send(Method::DELETE, &format!("/api/admin/helpdesk/scenarios/{short}"), None).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("scenario_used")), "{e}");

    // ================================================================ Ревью безопасности и корректности
    let (admin_p, eng2_p) = (one(PERSON, "admin").await, one(PERSON, "eng2").await);
    let eng1_cookies = eng1.cookies.clone();
    let eng2_cookies = eng2.cookies.clone();
    let start = |n: i64, scenario: String| {
        let mut eng1 = Browser { app: app.clone(), cookies: eng1_cookies.clone() };
        async move {
            let (code, b) =
                eng1.post(&format!("/api/helpdesk/tickets/{n}/scenarios"), json!({"scenario_id": scenario})).await;
            assert_eq!(code, StatusCode::CREATED, "{b}");
        }
    };
    let robot = |max: u32, mass: u32| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        async move {
            let body = json!({"auto_grant": false, "max_per_hour": max, "mass_threshold": mass});
            let (code, r) = admin.put("/api/admin/helpdesk/access/robot", body).await;
            assert_eq!(code, StatusCode::OK, "{r}");
            r
        }
    };
    let zones = json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS,
                       "user_ous": [format!("OU=Users,{BASE_DN}")], "groups": [g1, g2, g3, g4, g5, g6],
                       "create_ous": [new_ou], "create_requires_approval": false, "require_ticket": true});
    let (code, cfg) = admin.put("/api/admin/directory", zones.clone()).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    // Запрос доступа шага: id по шагу и ресурсу; решение владельца.
    let request = |step: &str, res: &str| {
        let pool = pool.clone();
        let (step, res): (Uuid, Uuid) = (step.parse().unwrap(), res.parse().unwrap());
        async move {
            let id: Uuid =
                sqlx::query_scalar("SELECT id FROM access_requests WHERE scenario_step_id = $1 AND resource_id = $2")
                    .bind(step)
                    .bind(res)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            id
        }
    };
    let owner = |req: Uuid, approve: bool| {
        let mut eng2 = Browser { app: app.clone(), cookies: eng2_cookies.clone() };
        async move {
            let (code, b) = eng2.post(&format!("/api/helpdesk/approvals/{req}"), json!({"approve": approve})).await;
            assert_eq!(code, StatusCode::OK, "{b}");
            b
        }
    };

    // --- Самосогласование: заявитель и запустивший не согласуют, руководитель-заявитель — отказ шага ---
    let check = scenario(json!({"name": "Только проверка", "steps": [
        step("approval", "", json!({"approver": c(json!("engineer"))})),
    ]}))
    .await;
    let (code, t) =
        eng2.post("/api/helpdesk/tickets", json!({"title": "Моя заявка", "site_id": site, "category_id": other})).await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    let n10 = t["number"].as_i64().unwrap();
    start(n10, check.clone()).await;
    pump(&core).await;
    let r = &run(&mut eng1, n10).await;
    let s10 = r["steps"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(statuses(r), ["waiting"], "{r}");
    for b in [&mut eng1, &mut eng2] {
        let (code, e) = b.post(&format!("/api/helpdesk/scenario-steps/{s10}/decide"), json!({"approve": true})).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "заявитель и запустивший не согласуют: {e}");
        let (_, list) = b.get("/api/helpdesk/scenario-approvals").await;
        assert!(!list.to_string().contains(&s10), "{list}");
    }
    let (code, b) = eng3.post(&format!("/api/helpdesk/scenario-steps/{s10}/decide"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    let self_boss = scenario(json!({"name": "Руководитель", "steps": [
        step("approval", "", json!({"approver": c(json!("manager")), "manager": c(json!(admin_p))})),
    ]}))
    .await;
    let n11 = ticket("Руководитель сам заявитель").await;
    start(n11, self_boss).await;
    pump(&core).await;
    let r = &run(&mut eng1, n11).await;
    assert_eq!(r["status"], "stopped", "{r}");
    assert!(r["error"].as_str().unwrap().contains("совпадает с заявителем"), "{r}");

    // --- «Остановить робота» между захватом шага и его выполнением: шаг возвращается в очередь ---
    let to_g4 = scenario(json!({"name": "В архив", "steps": [
        step("ad.add_groups", "", json!({"person": c(json!(emp)), "groups": c(json!([g4]))})),
    ]}))
    .await;
    let n12 = ticket("Остановка посреди шага").await;
    start(n12, to_g4.clone()).await;
    assert_eq!(pult_helpdesk::scenario::tick(&core).await.unwrap(), 1, "шаг захвачен");
    let (code, b) = admin.post("/api/admin/helpdesk/access/robot/stop", json!({})).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n12).await;
    let s12 = r["steps"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(statuses(r), ["queued"], "{r}");
    assert_eq!(ops_like(&pool, format!("robot:scn:{s12}:%")).await, 0, "остановлен — ни одной операции");
    let (code, b) = admin.post("/api/admin/helpdesk/access/robot/start", json!({})).await;
    assert_eq!(code, StatusCode::OK, "{b}");
    pult_helpdesk::scenario::tick(&core).await.unwrap();
    pump(&core).await;
    assert_eq!(run(&mut eng1, n12).await["status"], "done");
    assert!(dir.members("Архив").contains(&emp_dn));

    // --- Порог — на весь запуск: два шага по 2 и 1 объекту при пороге 2 ---
    let split = scenario(json!({"name": "По частям", "steps": [
        step("ad.remove_groups", "", json!({"person": c(json!(emp)), "groups": c(json!([g1, g2]))})),
        step("ad.remove_groups", "", json!({"person": c(json!(emp)), "groups": c(json!([g3]))})),
    ]}))
    .await;
    let n13 = ticket("Обход порога").await;
    start(n13, split).await;
    pump(&core).await;
    let r = &run(&mut eng1, n13).await;
    assert_eq!(statuses(r), ["done", "waiting"], "{r}");
    assert_eq!(r["steps"][1]["approver_kind"], "mass", "{r}");
    assert!(dir.members("Кадры").contains(&emp_dn), "до согласования — ничего");
    let (code, b) = eng2
        .post(
            &format!("/api/helpdesk/scenario-steps/{}/decide", r["steps"][1]["id"].as_str().unwrap()),
            json!({"approve": true}),
        )
        .await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    assert_eq!(run(&mut eng1, n13).await["status"], "done");
    assert!(!dir.members("Кадры").contains(&emp_dn));

    // --- Лимит в час — по операциям: шаг на 3 группы при остатке 2 ---
    let (_, st) = admin.get("/api/admin/helpdesk/access/robot").await;
    let used = st["last_hour"].as_u64().unwrap() as u32;
    robot(used + 2, 10).await;
    let three = scenario(json!({"name": "Три группы", "steps": [
        step("ad.add_groups", "", json!({"person": c(json!(emp)), "groups": c(json!([g1, g2, g3]))})),
    ]}))
    .await;
    let n14 = ticket("Лимит").await;
    start(n14, three).await;
    pump(&core).await;
    let r = &run(&mut eng1, n14).await;
    let s14 = r["steps"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(statuses(r), ["queued"], "лимит исчерпан посреди шага: {r}");
    assert_eq!(ops_like(&pool, format!("robot:scn:{s14}:%")).await, 2, "две операции из трёх");
    robot(1000, 10).await;
    pult_helpdesk::scenario::tick(&core).await.unwrap();
    pump(&core).await;
    assert_eq!(run(&mut eng1, n14).await["status"], "done");
    assert_eq!(ops_like(&pool, format!("robot:scn:{s14}:%")).await, 3, "сделанные не повторились");
    robot(1000, 2).await;

    // --- Зависший шаг: «выполняется» без задачи — остановка, «Продолжить» ---
    let n15 = ticket("Зависший шаг").await;
    start(n15, wait.clone()).await;
    pump(&core).await;
    let r = &run(&mut eng1, n15).await;
    sqlx::query(
        "UPDATE scenario_run_steps SET status = 'running', started_at = now() - interval '1 hour' WHERE id = $1::uuid",
    )
    .bind(r["steps"][0]["id"].as_str().unwrap())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE scenario_runs SET status = 'running' WHERE id = $1::uuid")
        .bind(r["id"].as_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    pult_helpdesk::scenario::tick(&core).await.unwrap();
    let r = &run(&mut eng1, n15).await;
    assert_eq!(r["status"], "stopped", "{r}");
    assert!(r["error"].as_str().unwrap().contains("завис"), "{r}");
    let (code, b) =
        eng1.post(&format!("/api/helpdesk/scenario-runs/{}/resume", r["id"].as_str().unwrap()), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    assert_eq!(statuses(&run(&mut eng1, n15).await)[0], "waiting");
    // Дата вне диапазона — ошибка шага, а не паника.
    let far = json!([step("wait_date", "", json!({"date": c(json!("8999-12-31")), "offset_days": c(json!(3650))}))]);
    let (code, pv) = admin
        .post("/api/helpdesk/scenarios/preview", json!({"ticket_number": n15, "steps": far, "category_id": null}))
        .await;
    assert_eq!(code, StatusCode::OK, "{pv}");
    assert!(pv[0]["warnings"].to_string().contains("вне допустимого диапазона"), "{pv}");

    // --- Пустая дата «Срок действия» из формы — ошибка шага, а не снятие срока ---
    let (code, until_cat) = admin
        .post(
            "/api/admin/helpdesk/categories",
            json!({"name": "Срок учётки", "kind": "request", "default_priority": "normal", "is_active": true,
                   "sort": 6, "form_schema": [
                       {"key": "who", "label": "Сотрудник", "type": "person", "required": true},
                       {"key": "until", "label": "До", "type": "date", "required": false}]}),
        )
        .await;
    assert!(code.is_success(), "{until_cat}");
    let until_cat = id(&until_cat);
    let (code, t) = admin
        .post(
            "/api/helpdesk/tickets",
            json!({"title": "Срок", "site_id": site, "category_id": until_cat, "form_answers": {"who": emp}}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    let expires = json!([
        step("approval", "", json!({"approver": c(json!("engineer"))})),
        step("ad.account_expires", "", json!({"person": field("who"), "date": field("until")})),
    ]);
    let (code, pv) = admin
        .post(
            "/api/helpdesk/scenarios/preview",
            json!({"ticket_number": t["number"], "steps": expires, "category_id": until_cat}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{pv}");
    assert!(pv[1]["warnings"].to_string().contains("date"), "пустая дата — не «убрать срок»: {pv}");

    // --- Отмена снимает операции AD запуска, которые ещё ждут согласования каталога ---
    let mut strict = zones.clone();
    strict["create_requires_approval"] = json!(true);
    let (code, cfg) = admin.put("/api/admin/directory", strict).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    let hire = scenario(json!({"name": "Создать на согласовании", "steps": [
        step("ad.create_user", "", json!({"last_name": c(json!("Отменов")), "first_name": c(json!("Олег")),
                                          "profile": c(json!(profile))})),
    ]}))
    .await;
    let n16 = ticket("Отмена до согласования").await;
    start(n16, hire).await;
    pump(&core).await;
    let r = &run(&mut eng1, n16).await;
    let key = format!("robot:scn:{}:0:0", r["steps"][0]["id"].as_str().unwrap());
    let op_status = |pool: PgPool, key: String| async move {
        let s: (String, Option<String>) =
            sqlx::query_as("SELECT status, error FROM directory_operations WHERE idempotency_key = $1")
                .bind(key)
                .fetch_one(&pool)
                .await
                .unwrap();
        s
    };
    assert_eq!(op_status(pool.clone(), key.clone()).await.0, "approval", "{r}");
    let (code, b) =
        eng1.post(&format!("/api/helpdesk/scenario-runs/{}/cancel", r["id"].as_str().unwrap()), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    let (status, error) = op_status(pool.clone(), key).await;
    assert_eq!((status.as_str(), error.as_deref()), ("failed", Some("Сценарий отменён.")));
    let (code, cfg) = admin.put("/api/admin/directory", zones.clone()).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");

    // --- Доступ: всегда через владельца; робот выдаёт сразу после согласования (автовыдача выключена) ---
    let res = |name: &'static str, group: String| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        async move {
            let (code, r) = admin
                .post(
                    "/api/admin/helpdesk/access/resources",
                    json!({"kind": "ad_group", "name": name, "group_dn": group, "owner_id": eng2_p}),
                )
                .await;
            assert_eq!(code, StatusCode::CREATED, "{r}");
            id(&r)
        }
    };
    let (r1, r2) = (res("Отчёты", g5.clone()).await, res("Касса", g6.clone()).await);
    let give = scenario(json!({"name": "Выдать отчёты", "steps": [
        step("access.grant", "", json!({"person": c(json!(emp)), "resources": c(json!([r1]))})),
    ]}))
    .await;
    let n17 = ticket("Доступ к отчётам").await;
    start(n17, give).await;
    pump(&core).await;
    let r = &run(&mut eng1, n17).await;
    let s17 = r["steps"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(statuses(r), ["waiting"], "{r}");
    let q = request(&s17, &r1).await;
    let pending: (String, Option<Uuid>) =
        sqlx::query_as("SELECT status, approver_id FROM access_requests WHERE id = $1")
            .bind(q)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, ("pending".to_string(), Some(eng2_p)), "решает владелец ресурса");
    owner(q, true).await;
    pump(&core).await;
    assert_eq!(run(&mut eng1, n17).await["status"], "done");
    assert!(dir.members("Отчёты").contains(&emp_dn), "выдано после согласования владельца");

    // --- «Забрать доступ» без ресурсов — только выданное по этой заявке ---
    let take = scenario(json!({"name": "Забрать всё", "steps": [
        step("access.revoke", "", json!({"person": c(json!(emp))})),
    ]}))
    .await;
    let n18 = ticket("Забрать не своё").await;
    start(n18, take.clone()).await;
    pump(&core).await;
    assert_eq!(run(&mut eng1, n18).await["status"], "done");
    assert!(dir.members("Отчёты").contains(&emp_dn), "доступ другой заявки не тронут");
    start(n17, take).await;
    pump(&core).await;
    let all = runs(&mut eng1, n17).await;
    assert!(all.iter().all(|x| x["status"] == "done"), "{all:?}");
    assert!(!dir.members("Отчёты").contains(&emp_dn), "забран доступ этой заявки");

    // --- Ресурс изменён до выдачи: шаг останавливается, «Продолжить» — снова владельцу; отказ снимает остальное ---
    let both = scenario(json!({"name": "Два ресурса", "steps": [
        step("access.grant", "", json!({"person": c(json!(emp)), "resources": c(json!([r1, r2]))})),
    ]}))
    .await;
    let n19 = ticket("Два ресурса").await;
    start(n19, both).await;
    pump(&core).await;
    let r = &run(&mut eng1, n19).await;
    let s19 = r["steps"][0]["id"].as_str().unwrap().to_string();
    let (q1, q2) = (request(&s19, &r1).await, request(&s19, &r2).await);
    let (code, b) = admin
        .put(
            &format!("/api/admin/helpdesk/access/resources/{r2}"),
            json!({"kind": "ad_group", "name": "Касса", "group_dn": g1, "owner_id": eng2_p}),
        )
        .await;
    assert!(code.is_success(), "{b}");
    pump(&core).await;
    let r = &run(&mut eng1, n19).await;
    assert_eq!(r["status"], "stopped", "{r}");
    assert!(r["error"].as_str().unwrap().contains("изменён администратором"), "{r}");
    let (code, b) =
        eng1.post(&format!("/api/helpdesk/scenario-runs/{}/resume", r["id"].as_str().unwrap()), json!({})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    pump(&core).await;
    let st_of = |pool: PgPool, q: Uuid| async move {
        let s: String = sqlx::query_scalar("SELECT status FROM access_requests WHERE id = $1")
            .bind(q)
            .fetch_one(&pool)
            .await
            .unwrap();
        s
    };
    assert_eq!(st_of(pool.clone(), q2).await, "pending", "снова у владельца");
    owner(q1, false).await;
    pump(&core).await;
    let r = &run(&mut eng1, n19).await;
    assert_eq!(r["status"], "failed", "отказ владельца окончателен: {r}");
    assert_eq!(st_of(pool.clone(), q2).await, "rejected", "второй запрос шага снят");
    let (code, e) = eng2.post(&format!("/api/helpdesk/approvals/{q2}"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::CONFLICT, "снятое не согласовать: {e}");

    // --- Свою учётку робот не меняет и по согласованию владельца ---
    let mine = scenario(json!({"name": "Доступ заявителю", "steps": [
        step("access.grant", "", json!({"person": requester, "resources": c(json!([r1]))})),
    ]}))
    .await;
    let (code, t) = eng1
        .post("/api/helpdesk/tickets", json!({"title": "Себе доступ", "site_id": site, "category_id": other}))
        .await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    let n20 = t["number"].as_i64().unwrap();
    start(n20, mine).await;
    pump(&core).await;
    let r = &run(&mut eng1, n20).await;
    owner(request(r["steps"][0]["id"].as_str().unwrap(), &r1).await, true).await;
    pump(&core).await;
    let r = &run(&mut eng1, n20).await;
    assert_eq!(r["status"], "stopped", "запустивший — сам заявитель: {r}");
    let eng1_dn: String = sqlx::query_scalar("SELECT dn FROM ad_accounts WHERE sam_account_name = 'eng1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!dir.members("Отчёты").contains(&eng1_dn), "своя учётка не изменена");
}
