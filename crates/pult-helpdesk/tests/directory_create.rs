//! Создание учётки AD (ADR-0007, этап 2) на настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.
//!
//! Сценарий: без области создания операция недоступна; профиль учётки; предпросмотр с коллизиями логина, UPN
//! и CN (какие логины заняты — не сообщается); запрос из заявки «Новый сотрудник» для сотрудника справочника
//! (нужно право править справочник, ФИО должно совпасть, второй запрос для того же сотрудника — отказ);
//! согласование вторым человеком (он видит сотрудника); запись по шагам, пароль один раз, связь с сотрудником,
//! пункт чек-листа; сбой на шаге пароля — «создана, но отключена», повтор без дубля и без второго пароля;
//! повтор не трогает учётку, которой пользовались, и чужую учётку с тем же DN (имена — заново); сбой до записи —
//! повтор подбирает имена заново; две выполняемые операции не займут одно имя, выполнение — только из очереди;
//! запрет вне области, во встроенном контейнере, в привилегированной группе (по SID, вложенной, без SID);
//! дубль по ФИО и OU; отказ при согласовании.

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
    let name = format!("pult_dircreate_{}", std::process::id());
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

#[tokio::test]
async fn create_user_acceptance() {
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
    let mut same_cn = FakeUser::person("ivanov.ip", "Иванов", "Иван", 12);
    same_cn.display = "Иванов Иван Петрович".into();
    same_cn.dn_override = Some(format!("CN=Иванов Иван Петрович,{new_ou}"));
    let mut same_upn = FakeUser::person("other2", "Другов", "Олег", 11);
    same_upn.upn = Some("i.ivanov2@pult.test".into());
    let dir = Directory::new(vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("eng2", "Кадров", "Второй", 3),
        FakeUser::person("eng3", "Согласов", "Третий", 4),
        // Занят логин i.ivanov, UPN i.ivanov2@…, CN «Иванов Иван Петрович» в OU создания.
        FakeUser::person("i.ivanov", "Иванов", "Илья", 10),
        same_upn,
        same_cn,
    ]);
    dir.add_ou(&new_ou);
    dir.add_group("Бухгалтерия-папка", &[]);
    dir.add_privileged_group("Domain Admins", 512);
    // Обычная на вид группа, вложенная в Domain Admins, и группа, у которой не читается objectSid.
    dir.add_group("Админы-филиала", &[]);
    dir.nest_group("Domain Admins", "Админы-филиала");
    dir.add_group_without_sid("Без-SID");
    let accounting = Directory::group_dn("Бухгалтерия-папка");
    let domain_admins = Directory::group_dn("Domain Admins");
    let nested_admins = Directory::group_dn("Админы-филиала");
    let no_sid = Directory::group_dn("Без-SID");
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
            files_dir: std::env::temp_dir().join(format!("pult-dircreate-{}", std::process::id())),
        },
    };
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .merge(<CoreModule as Module<St>>::routes(&CoreModule))
        .merge(<PeopleModule as Module<St>>::routes(&PeopleModule))
        .merge(<HelpdeskModule as Module<St>>::routes(&HelpdeskModule))
        .merge(<DirectoryModule as Module<St>>::routes(&DirectoryModule))
        .split_for_parts();
    let app: Router = router.with_state(st.clone());
    // Фоновая задача — так же, как её вызывает очередь.
    let run = |op: &Value| {
        let core = st.core.clone();
        let op: Uuid = op["id"].as_str().unwrap().parse().unwrap();
        async move { pult_helpdesk::access::run_operation(&core, op, false).await.unwrap() }
    };
    let adds = || dc.stats.adds.load(Ordering::Relaxed);

    let mut admin = Browser::login(&app, "admin").await;
    let (code, s) = admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
    assert_eq!(code, StatusCode::OK, "{s}");
    let mut eng1 = Browser::login(&app, "eng1").await;
    let mut eng2 = Browser::login(&app, "eng2").await;
    let mut eng3 = Browser::login(&app, "eng3").await;
    let user_id = |login: &'static str| {
        let pool = pool.clone();
        async move {
            let id: Uuid = sqlx::query_scalar(
                "SELECT u.id FROM users u JOIN ad_accounts a ON a.id = u.ad_account_id WHERE a.sam_account_name = $1",
            )
            .bind(login)
            .fetch_one(&pool)
            .await
            .unwrap();
            id
        }
    };
    let (u1, u2, u3) = (user_id("eng1").await, user_id("eng2").await, user_id("eng3").await);
    sqlx::query("INSERT INTO roles (code, name) VALUES ('account_creator', 'Кадровик AD')")
        .execute(&pool)
        .await
        .unwrap();
    let (code, b) = admin
        .put(
            "/api/admin/roles/account_creator/permissions",
            json!({"permissions": ["directory.user.create", "directory.account.view"]}),
        )
        .await;
    assert!(code.is_success(), "{b}");
    for (u, roles) in [
        (u1, json!(["engineer"])),
        (u2, json!(["engineer", "account_creator"])),
        (u3, json!(["engineer", "account_creator"])),
    ] {
        let (code, b) = admin.put(&format!("/api/admin/users/{u}/roles"), json!({"roles": roles})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
    // Робот учётки не создаёт: разрешения у его роли нет.
    let robot_can: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM role_permissions rp JOIN roles r ON r.id = rp.role_id
                         WHERE r.code = 'robot' AND rp.permission = 'directory.user.create')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!robot_can);

    let form = |last: &str, first: &str, middle: &str, ou: &str, groups: Value| {
        json!({"last_name": last, "first_name": first, "middle_name": middle, "ou": ou, "groups": groups,
               "attributes": {"title": "Бухгалтер"}})
    };

    // --- Пустая область создания — операция недоступна ---
    let ivanov = form("Иванов", "Иван", "Петрович", &new_ou, json!([accounting]));
    let (code, e) = eng2.post("/api/directory/users/preview", ivanov.clone()).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "область не задана: {e}");
    let settings = |create_ous: Value, approval: bool| {
        json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS,
               "user_ous": [format!("OU=Users,{BASE_DN}")], "groups": [accounting, domain_admins, nested_admins, no_sid],
               "attributes": ["title", "department"], "create_ous": create_ous,
               "create_requires_approval": approval})
    };
    let (code, e) = admin.put("/api/admin/directory", settings(json!([format!("CN=Users,{BASE_DN}")]), true)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "встроенный контейнер в области создания: {e}");
    let (code, cfg) = admin.put("/api/admin/directory", settings(json!([new_ou]), true)).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    assert_eq!(
        (cfg["create_requires_approval"].as_bool(), cfg["default_upn_suffix"].as_str()),
        (Some(true), Some("pult.test"))
    );

    // --- Профиль учётки ---
    let (code, e) = admin
        .post("/api/admin/directory/profiles", json!({"name": "Бухгалтерия", "ou": format!("CN=Users,{BASE_DN}")}))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "профиль во встроенном контейнере: {e}");
    let (code, e) = admin
        .post("/api/admin/directory/profiles", json!({"name": "Бухгалтерия", "groups": ["CN=Other,DC=pult,DC=test"]}))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "группа не из разрешённых: {e}");
    let (code, p) = admin
        .post(
            "/api/admin/directory/profiles",
            json!({"name": "Бухгалтерия", "ou": new_ou, "groups": [accounting], "attributes": {"title": "Бухгалтер"},
                   "upn_suffix": "pult.test"}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{p}");
    let (code, e) = eng2.get("/api/admin/directory/profiles").await;
    assert_eq!(code, StatusCode::FORBIDDEN, "профили настраивает directory.manage: {e}");
    let (code, opts) = eng2.get("/api/directory/create-options").await;
    assert_eq!(code, StatusCode::OK, "{opts}");
    assert_eq!(opts["ous"], json!([new_ou]));
    assert_eq!(opts["upn_suffixes"], json!(["pult.test"]));
    assert_eq!(opts["profiles"][0]["groups"], json!([accounting]));
    assert_eq!((opts["writer"].as_bool(), opts["ldaps"].as_bool()), (Some(true), Some(true)));
    let (code, _) = eng1.get("/api/directory/create-options").await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // --- Предпросмотр: коллизии логина (sAM и UPN по домену) и CN в OU ---
    let (code, e) = eng1.post("/api/directory/users/preview", ivanov.clone()).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "без directory.user.create: {e}");
    let (code, pv) = eng2.post("/api/directory/users/preview", ivanov.clone()).await;
    assert_eq!(code, StatusCode::OK, "{pv}");
    assert_eq!(pv["login"], "i.ivanov3", "i.ivanov — занят логин, i.ivanov2 — занят UPN: {pv}");
    assert_eq!(pv["login_adjusted"], true, "подобран другой логин — но какие заняты, не сообщается: {pv}");
    assert!(pv.get("skipped_logins").is_none(), "{pv}");
    assert_eq!(pv["approver_missing"], false);
    assert_eq!(pv["upn"], "i.ivanov3@pult.test");
    assert_eq!(pv["cn"], "Иванов Иван Петрович 2");
    assert_eq!(pv["dn"], format!("CN=Иванов Иван Петрович 2,{new_ou}"));
    assert_eq!(pv["groups"], json!([accounting]));
    assert_eq!(pv["requires_approval"], true);
    for (ou, why) in [
        (format!("CN=Users,{BASE_DN}"), "встроенный контейнер"),
        (format!("OU=Users,{BASE_DN}"), "OU вне области создания"),
    ] {
        let (code, e) = eng2.post("/api/directory/users/preview", form("Петров", "Пётр", "", &ou, json!([]))).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{why}: {e}");
    }
    let (code, e) = eng2
        .post(
            "/api/directory/users/preview",
            form("Петров", "Пётр", "", &new_ou, json!(["CN=Other,OU=Groups,DC=pult,DC=test"])),
        )
        .await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("group_not_allowed")), "{e}");
    // Ручной логин занят — общий ответ «недоступен», без подробностей (кем и что именно занято).
    let mut manual = form("Петров", "Пётр", "", &new_ou, json!([]));
    manual["login"] = json!("i.ivanov");
    let (code, e) = eng2.post("/api/directory/users/preview", manual).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{e}");
    let msg = e["message"].as_str().unwrap();
    assert!(msg.contains("Логин недоступен") && !msg.contains("UPN") && !msg.contains("i.ivanov"), "{msg}");
    // Невидимые символы управления направлением текста в ФИО — отказ.
    let (code, e) =
        eng2.post("/api/directory/users/preview", form("Пет\u{202E}ров", "Пётр", "", &new_ou, json!([]))).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{e}");
    assert_eq!(adds(), 0, "предпросмотр ничего не пишет");

    // --- Приём на работу: заявка «Новый сотрудник», сотрудник без учётки ---
    let person: Uuid = sqlx::query_scalar(
        "INSERT INTO persons (last_name, first_name, middle_name, source) VALUES ('Иванов', 'Иван', 'Петрович', 'manual') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let (_, site) =
        admin.post("/api/admin/sites", json!({"name": "Офис А", "timezone": "Europe/Moscow", "is_active": true})).await;
    let site = id(&site);
    let (code, r) =
        admin.put(&format!("/api/admin/sites/{site}/engineers"), json!({"l1": [u1, u2, u3], "l2": []})).await;
    assert!(code.is_success(), "{r}");
    let (_, cats) = admin.get("/api/helpdesk/categories").await;
    let cat = cats[0]["id"].clone();
    let (_, tpls) = admin.get("/api/helpdesk/templates").await;
    let tpl = tpls.as_array().unwrap().iter().find(|t| t["name"] == "Новый сотрудник").unwrap()["id"].clone();
    let (code, t) = admin
        .post("/api/helpdesk/tickets", json!({"title": "", "site_id": site, "category_id": cat, "template_id": tpl}))
        .await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    let n = t["number"].as_i64().unwrap();
    let (_, card) = eng2.get(&format!("/api/helpdesk/tickets/{n}")).await;
    let item = card["checklist"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["action"] == "directory.create_user")
        .unwrap_or_else(|| panic!("в шаблоне «Новый сотрудник» нет пункта «Создать учётку AD»: {card}"))["id"]
        .clone();
    let (code, e) = eng2
        .post(&format!("/api/helpdesk/tickets/{n}/checklist/{}/run", item.as_str().unwrap()), json!({"login": "x"}))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "пункт создания — формой, не кнопкой «Выполнить»: {e}");

    let mut req = json!({"user": ivanov, "basis": "Приём на работу", "ticket_number": n, "checklist_item_id": item,
                         "idempotency_key": "create-ivanov-1", "confirm": true});
    req["user"]["person_id"] = json!(person);
    let (code, e) = eng1.post("/api/directory/users", req.clone()).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    // Связать учётку с сотрудником — только с правом править справочник.
    let (code, e) = eng2.post("/api/directory/users", req.clone()).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "без phonebook.edit: {e}");
    sqlx::query(
        "INSERT INTO role_permissions (role_id, permission) SELECT id, 'phonebook.edit' FROM roles WHERE code = 'account_creator'",
    )
    .execute(&pool)
    .await
    .unwrap();
    // ФИО формы — не ФИО выбранного сотрудника: отказ (иначе учётку «Петрова» привязали бы к Иванову).
    let mut other = req.clone();
    other["user"]["first_name"] = json!("Илья");
    other["idempotency_key"] = json!("create-ivanov-x");
    let (code, e) = eng2.post("/api/directory/users", other).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("person_mismatch")), "{e}");
    let (code, op) = eng2.post("/api/directory/users", req.clone()).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op}");
    assert_eq!((op["status"].as_str(), op["approval"].as_str()), (Some("approval"), Some("pending")), "{op}");
    assert_eq!(op["login"], "i.ivanov3");
    assert_eq!(op["person_id"], json!(person));
    assert_eq!(run(&op).await["status"], "approval", "до согласования задача ничего не делает");
    assert_eq!(adds(), 0);
    let notified = |user: Uuid, kind: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM notifications WHERE user_id = $1 AND kind = $2)",
            )
            .bind(user)
            .bind(kind)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    // Второй запрос для того же сотрудника, пока первый не завершён, — отказ.
    let mut dup = req.clone();
    dup["idempotency_key"] = json!("create-ivanov-dup");
    let (code, e) = eng2.post("/api/directory/users", dup).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("already_requested")), "{e}");
    assert!(notified(u3, "directory.approval").await, "согласующий получил уведомление");
    assert!(notified(user_id("admin").await, "directory.approval").await, "суперадминистратор — тоже");
    assert!(!notified(u2, "directory.approval").await, "запросившему — нет");

    // --- Согласование: не сам запросивший и не без права ---
    let opid = id(&op);
    let (code, e) = eng2.post(&format!("/api/directory/operations/{opid}/decision"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "свою операцию согласует другой: {e}");
    let (code, e) = eng1.post(&format!("/api/directory/operations/{opid}/decision"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, list) = eng3.get("/api/directory/approvals").await;
    assert_eq!(code, StatusCode::OK, "{list}");
    let mine = list.as_array().unwrap().iter().find(|o| o["id"] == op["id"]).unwrap_or_else(|| panic!("{list}"));
    assert_eq!(mine["for_person_name"], "Иванов Иван Петрович", "согласующий видит сотрудника: {mine}");
    let (code, d) = eng3
        .post(&format!("/api/directory/operations/{opid}/decision"), json!({"approve": true, "comment": "Ок"}))
        .await;
    assert_eq!(code, StatusCode::OK, "{d}");
    assert_eq!((d["status"].as_str(), d["approval"].as_str()), (Some("queued"), Some("approved")));
    assert_eq!(d["params"]["create"]["approved"]["login"], "i.ivanov3", "согласованные имена запомнены: {d}");
    let (code, _) = eng3.post(&format!("/api/directory/operations/{opid}/decision"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::CONFLICT, "решение принимается один раз");
    assert!(notified(u2, "directory.approval_decided").await);

    // --- Запись: создана, включена, пароль, группа, атрибуты, связь с сотрудником, пункт чек-листа ---
    let done = run(&op).await;
    assert_eq!(done["status"], "done", "{done}");
    assert_eq!(done["verified"], true);
    assert_eq!((done["has_password"].as_bool(), done["has_account"].as_bool()), (Some(true), Some(true)));
    let dn = format!("CN=Иванов Иван Петрович 2,{new_ou}");
    assert_eq!(done["created_dn"], dn);
    assert_eq!(adds(), 1);
    let created = dir.snapshot().into_iter().find(|u| u.sam == "i.ivanov3").expect("учётка создана");
    assert_eq!(created.dn(), dn);
    assert_eq!(created.uac & 2, 0, "включена");
    assert_eq!(created.pwd_last_set, 0, "сменить пароль при входе");
    assert_eq!(created.upn.as_deref(), Some("i.ivanov3@pult.test"));
    assert_eq!(created.extra.get("title").map(String::as_str), Some("Бухгалтер"));
    assert!(created.mail.is_none(), "почта не создаётся");
    assert!(dir.members("Бухгалтерия-папка").iter().any(|m| m.eq_ignore_ascii_case(&dn)));
    let temp = created.password.clone().expect("пароль задан");
    let (code, pw) = eng2.post(&format!("/api/directory/operations/{opid}/password"), json!({})).await;
    assert_eq!(code, StatusCode::OK, "{pw}");
    assert_eq!(pw["password"].as_str(), Some(temp.as_str()));
    let (code, _) = eng2.post(&format!("/api/directory/operations/{opid}/password"), json!({})).await;
    assert_eq!(code, StatusCode::GONE, "пароль показывается один раз");
    let linked: Option<String> = sqlx::query_scalar(
        "SELECT a.sam_account_name FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id WHERE p.id = $1",
    )
    .bind(person)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(linked.as_deref(), Some("i.ivanov3"), "учётка связана с сотрудником");
    let (_, card) = eng2.get(&format!("/api/helpdesk/tickets/{n}")).await;
    let it = card["checklist"].as_array().unwrap().iter().find(|i| i["id"] == item).unwrap().clone();
    assert!(it["done_at"].is_string(), "пункт чек-листа выполнен: {it}");
    let notes: Vec<String> = sqlx::query_scalar(
        "SELECT c.body FROM ticket_comments c JOIN tickets t ON t.id = c.ticket_id WHERE t.number = $1",
    )
    .bind(n)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(notes.iter().any(|c| c.contains("i.ivanov3 создана в AD")), "{notes:?}");
    let audit: Vec<Value> =
        sqlx::query_scalar("SELECT details FROM audit_log WHERE action = 'directory.user.create' ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0]["verified"], true);
    assert!(!audit[0].to_string().contains(&temp), "пароля нет в аудите");
    // Повтор того же запроса — та же операция, второй учётки нет; повтор задачи ничего не пишет.
    let (code, again) = eng2.post("/api/directory/users", req.clone()).await;
    assert_eq!((code, again["id"].clone()), (StatusCode::ACCEPTED, op["id"].clone()));
    run(&op).await;
    assert_eq!(adds(), 1);
    // У сотрудника уже есть учётка — второй не создать.
    let mut twice = req.clone();
    twice["idempotency_key"] = json!("create-ivanov-2");
    let (code, e) = eng2.post("/api/directory/users", twice).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{e}");

    // --- Без согласования; сбой на шаге пароля — «создана, но отключена»; повтор продолжает ---
    let (code, cfg) = admin.put("/api/admin/directory", settings(json!([new_ou]), false)).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    dir.fail_passwords(true);
    let petrov = json!({"user": form("Петров", "Пётр", "", &new_ou, json!([accounting])), "basis": "Приём",
                        "idempotency_key": "create-petrov-1", "confirm": true});
    let (code, op2) = eng2.post("/api/directory/users", petrov.clone()).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op2}");
    assert_eq!((op2["status"].as_str(), op2["approval"].as_str()), (Some("queued"), None));
    assert!(notified(user_id("admin").await, "directory.user_create").await, "суперадминистратору — уведомление");
    let failed = run(&op2).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let err = failed["error"].as_str().unwrap();
    assert!(err.contains("p.petrov создана, но отключена"), "{err}");
    assert_eq!(adds(), 2);
    let p = dir.snapshot().into_iter().find(|u| u.sam == "p.petrov").unwrap();
    assert_ne!(p.uac & 2, 0, "осталась отключённой");
    let state = |op: &Value| {
        let pool = pool.clone();
        let op: Uuid = op["id"].as_str().unwrap().parse().unwrap();
        async move {
            let r: (Option<String>, Option<String>, bool, bool) = sqlx::query_as(
                "SELECT created_dn, created_guid, password_set, create_secret IS NOT NULL
                   FROM directory_operations WHERE id = $1",
            )
            .bind(op)
            .fetch_one(&pool)
            .await
            .unwrap();
            r
        }
    };
    let (_, guid, password_set, sealed) = state(&op2).await;
    assert_eq!(guid.as_deref(), Some(p.guid_string().as_str()), "objectGUID запомнен сразу после создания");
    assert!(!password_set && sealed, "пароль не задан, но уже выбран (и хранится зашифрованным)");
    assert_eq!(failed["has_password"], false, "до успеха пароль не показывается");
    assert!(
        !dir.members("Бухгалтерия-папка").iter().any(|m| m.eq_ignore_ascii_case(&p.dn())),
        "в группы — после пароля"
    );
    dir.fail_passwords(false);
    let op2id = id(&op2);
    let (code, e) = eng1.post(&format!("/api/directory/operations/{op2id}/retry"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{e}");
    let (code, e) = eng3.post(&format!("/api/directory/operations/{op2id}/retry"), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "повторяет автор или администратор каталога, не любой с правом: {e}");
    // Повтор с тем же ключом продолжает ту же операцию.
    let (code, again) = eng2.post("/api/directory/users", petrov.clone()).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{again}");
    assert_eq!((again["id"].clone(), again["status"].as_str()), (op2["id"].clone(), Some("queued")));
    let fixed = run(&op2).await;
    assert_eq!(fixed["status"], "done", "{fixed}");
    assert_eq!(adds(), 2, "дубля нет");
    assert_eq!(dir.snapshot().iter().filter(|u| u.sam.starts_with("p.petrov")).count(), 1);
    let p = dir.snapshot().into_iter().find(|u| u.sam == "p.petrov").unwrap();
    assert_eq!((p.uac & 2, p.pwd_last_set), (0, 0));
    assert!(dir.members("Бухгалтерия-папка").iter().any(|m| m.eq_ignore_ascii_case(&p.dn())));
    let (code, pw) = eng2.post(&format!("/api/directory/operations/{op2id}/password"), json!({})).await;
    assert_eq!(code, StatusCode::OK, "{pw}");
    assert_eq!(pw["password"].as_str(), p.password.as_deref(), "показан тот пароль, что задан в AD");

    // --- Повтор не трогает учётку, которой уже пользовались ---
    dir.fail_passwords(true);
    let novikov = json!({"user": form("Новиков", "Никита", "", &new_ou, json!([])), "basis": "Приём",
                         "idempotency_key": "create-novikov-1", "confirm": true});
    let (_, op5) = eng2.post("/api/directory/users", novikov).await;
    assert_eq!(run(&op5).await["status"], "failed");
    dir.fail_passwords(false);
    dir.log_on("n.novikov");
    let (code, e) = eng2.post(&format!("/api/directory/operations/{}/retry", id(&op5)), json!({})).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{e}");
    let r = run(&op5).await;
    assert_eq!(r["status"], "failed", "{r}");
    assert!(r["error"].as_str().unwrap().contains("Учёткой уже пользовались"), "{r}");
    let n5 = dir.snapshot().into_iter().find(|u| u.sam == "n.novikov").unwrap();
    assert!(n5.password.is_none() && n5.uac & 2 != 0, "пароль не задан, учётка не включена");

    // --- Между запусками учётку сделали администратором домена (основной группой, adminCount ещё нет) ---
    dir.fail_passwords(true);
    let belov = json!({"user": form("Белов", "Борис", "", &new_ou, json!([])), "basis": "Приём",
                       "idempotency_key": "create-belov-1", "confirm": true});
    let (_, op7) = eng2.post("/api/directory/users", belov).await;
    assert_eq!(run(&op7).await["status"], "failed");
    dir.fail_passwords(false);
    dir.set_primary_group("b.belov", "Domain Admins");
    let (code, e) = eng2.post(&format!("/api/directory/operations/{}/retry", id(&op7)), json!({})).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{e}");
    let r = run(&op7).await;
    assert_eq!(r["status"], "failed", "{r}");
    assert!(r["error"].as_str().unwrap().contains("привилегированная"), "{r}");
    let b = dir.snapshot().into_iter().find(|u| u.sam == "b.belov").unwrap();
    assert!(b.password.is_none() && b.uac & 2 != 0, "пароль не задан, учётка не включена");

    // --- Чужая учётка с тем же DN (наша исчезла): повтор не «доводит» её, а подбирает имена заново ---
    dir.fail_passwords(true);
    let orlov = json!({"user": form("Орлов", "Олег", "", &new_ou, json!([])), "basis": "Приём",
                       "idempotency_key": "create-orlov-1", "confirm": true});
    let (_, op6) = eng2.post("/api/directory/users", orlov).await;
    assert_eq!(run(&op6).await["status"], "failed");
    dir.fail_passwords(false);
    let ours = dir.snapshot().into_iter().find(|u| u.sam == "o.orlov").unwrap();
    dir.remove("o.orlov");
    let mut stranger = FakeUser::person("o.orlov", "Орлов", "Олег", 200);
    stranger.display = "Орлов Олег".into();
    stranger.dn_override = Some(ours.dn());
    stranger.last_logon = 0;
    stranger.pwd_last_set = 0;
    dir.add(stranger.clone());
    let adds_before = adds();
    let (code, e) = eng2.post(&format!("/api/directory/operations/{}/retry", id(&op6)), json!({})).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{e}");
    let r = run(&op6).await;
    assert_eq!(r["status"], "done", "{r}");
    assert_eq!(r["login"], "o.orlov2", "{r}");
    assert_eq!(r["created_dn"], format!("CN=Орлов Олег 2,{new_ou}"));
    assert_eq!(adds(), adds_before + 1, "создана новая учётка");
    let st = dir.snapshot().into_iter().find(|u| u.guid_seed == 200).unwrap();
    assert!(st.password.is_none() && st.uac == stranger.uac, "чужую учётку не трогали");
    let (code, e) = eng2.post(&format!("/api/directory/operations/{op2id}/retry"), json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "выполненную не повторить: {e}");

    // --- Привилегированная группа (по SID), даже если её внесли в разрешённые: учётка не создаётся ---
    let sidorov = json!({"user": form("Сидоров", "Семён", "", &new_ou, json!([domain_admins])), "basis": "Приём",
                         "idempotency_key": "create-sidorov-1", "confirm": true});
    let (code, op3) = eng2.post("/api/directory/users", sidorov).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op3}");
    let r = run(&op3).await;
    assert_eq!(r["status"], "failed");
    assert!(r["error"].as_str().unwrap().contains("привилегированная"), "{r}");
    let adds_now = adds();
    let (dn3, guid3, _, _) = state(&op3).await;
    assert!(guid3.is_none(), "в AD ничего не записано");
    // Вложенная в привилегированную и группа без objectSid — тоже отказ.
    for (key, group, why) in
        [("create-nested-1", &nested_admins, "привилегированная"), ("create-nosid-1", &no_sid, "objectSid")]
    {
        let body = json!({"user": form("Тихонов", "Тимур", "", &new_ou, json!([group])), "basis": "Приём",
                          "idempotency_key": key, "confirm": true});
        let (code, o) = eng2.post("/api/directory/users", body).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{o}");
        let r = run(&o).await;
        assert_eq!(r["status"], "failed", "{r}");
        assert!(r["error"].as_str().unwrap().contains(why), "{why}: {r}");
    }
    assert_eq!(adds(), adds_now, "ничего не создано");
    // Сбой до записи; тем временем DN заняла чужая учётка. Группу исправили — повтор подбирает имена заново.
    let dn3 = dn3.expect("DN запомнен до записи");
    let mut taken = FakeUser::person("s.sidorov", "Сидоров", "Семён", 201);
    taken.dn_override = Some(dn3.clone());
    dir.add(taken);
    sqlx::query("UPDATE directory_operations SET params = jsonb_set(params, '{create,groups}', '[]') WHERE id = $1")
        .bind(id(&op3).parse::<Uuid>().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let (code, e) = eng2.post(&format!("/api/directory/operations/{}/retry", id(&op3)), json!({})).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{e}");
    let r = run(&op3).await;
    assert_eq!(r["status"], "done", "{r}");
    assert_eq!(r["login"], "s.sidorov2");
    assert_ne!(r["created_dn"].as_str(), Some(dn3.as_str()), "DN перезаписан: {r}");
    assert_eq!(adds(), adds_now + 1);

    // --- Две выполняемые операции не займут одно имя; выполнение — только из очереди ---
    let a = json!({"user": form("Смирнов", "Сергей", "", &new_ou, json!([])), "basis": "Приём",
                   "idempotency_key": "create-smirnov-1", "confirm": true});
    let b = json!({"user": form("Смирнов", "Святослав", "", &new_ou, json!([])), "basis": "Приём",
                   "idempotency_key": "create-smirnov-2", "confirm": true});
    let (_, opa) = eng2.post("/api/directory/users", a).await;
    let (_, opb) = eng2.post("/api/directory/users", b).await;
    assert_eq!((opa["login"].as_str(), opb["login"].as_str()), (Some("s.smirnov"), Some("s.smirnov")));
    // Операция A «выполняется» (заняла имя, в AD ещё ничего): B подберёт другое.
    let (ida, idb) = (id(&opa).parse::<Uuid>().unwrap(), id(&opb).parse::<Uuid>().unwrap());
    sqlx::query(
        "UPDATE directory_operations SET status = 'running', created_dn = params #>> '{create,dn}' WHERE id = $1",
    )
    .bind(ida)
    .execute(&pool)
    .await
    .unwrap();
    let clash = sqlx::query(
        "UPDATE directory_operations SET status = 'running', params = jsonb_set(params, '{create,login}', '\"S.Smirnov\"'),
                created_dn = 'CN=x,' || $2 WHERE id = $1",
    )
    .bind(idb)
    .bind(&new_ou)
    .execute(&pool)
    .await;
    assert!(clash.is_err(), "уникальный индекс: один логин — одна выполняемая операция");
    let rb = run(&opb).await;
    assert_eq!((rb["status"].as_str(), rb["login"].as_str()), (Some("done"), Some("s.smirnov2")), "{rb}");
    // A «зависла» в running (сервер остановился): задача её не выполняет второй раз, итог — «прервалось».
    let ra = run(&opa).await;
    assert_eq!(ra["status"], "failed", "{ra}");
    assert!(ra["error"].as_str().unwrap().contains("прервалось"), "{ra}");
    let (code, e) = eng2.post(&format!("/api/directory/operations/{ida}/retry"), json!({})).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{e}");
    let ra = run(&opa).await;
    assert_eq!((ra["status"].as_str(), ra["login"].as_str()), (Some("done"), Some("s.smirnov")), "{ra}");
    // Администратор каталога может повторить чужую операцию.
    let (code, e) = admin.post(&format!("/api/directory/operations/{}/retry", id(&op5)), json!({})).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{e}");

    // --- Отказ при согласовании ---
    let (code, _) = admin.put("/api/admin/directory", settings(json!([new_ou]), true)).await;
    assert_eq!(code, StatusCode::OK);
    let kuz = json!({"user": form("Кузнецов", "Карл", "", &new_ou, json!([])), "basis": "Приём",
                     "idempotency_key": "create-kuz-1", "confirm": true});
    let (_, op4) = eng2.post("/api/directory/users", kuz.clone()).await;
    let op4id = id(&op4);
    // Без сотрудника: то же ФИО в той же OU, пока первое не завершено, — отказ.
    let mut kuz2 = kuz;
    kuz2["idempotency_key"] = json!("create-kuz-2");
    let (code, e) = eng2.post("/api/directory/users", kuz2).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("already_requested")), "{e}");
    let (code, d) = eng3
        .post(
            &format!("/api/directory/operations/{op4id}/decision"),
            json!({"approve": false, "comment": "Нет приказа"}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{d}");
    assert_eq!((d["status"].as_str(), d["approval"].as_str()), (Some("failed"), Some("rejected")));
    assert_eq!(d["decision_comment"], "Нет приказа");
    assert_eq!(run(&op4).await["status"], "failed");
    let (code, _) = eng2.post(&format!("/api/directory/operations/{op4id}/retry"), json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "отклонённую не повторить");
    assert!(!dir.snapshot().iter().any(|u| u.sam == "k.kuznetsov"));

    dc.stop().await;
}
