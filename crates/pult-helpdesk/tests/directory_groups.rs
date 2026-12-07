//! Группы AD (ADR-0007, этап 3) на настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.
//!
//! Сценарий: без «OU для групп» операции недоступны, встроенный контейнер в настройке — отказ; создание группы
//! (тип и область — `groupType`, описание, владелец из каталога) без согласования, точечное обновление зеркала;
//! коллизии `sAMAccountName` и `cn` по домену; повтор без дубля (группа, созданная прерванной попыткой, — та же,
//! в том числе без запомненного objectGUID — по имени и типу), чужой объект по DN не трогается; изменение описания
//! и владельца с аудитом «было/стало»; привилегированный владелец — отказ при запросе и перед записью;
//! привилегированная группа (по вложенности) и группа вне OU групп — отказ; группа в OU групп разрешена для
//! состава (добавить — сотрудника, убрать — учётку со страницы группы); список, группа и участники из зеркала
//! (поиск, страницы), группа вне области — 403, состав привилегированной не хранится, «Обновить из AD» — с правом
//! и не чаще раза в 30 секунд; удаление — непустой, основной, используемой ресурсом (DN с пробелами),
//! с ожидающими операциями состава, с участниками в зеркале при пустом ответе AD — отказ; пустой — через
//! согласование вторым человеком, аудит с полным описанием; удаление, прерванное после записи, — «выполнена» по
//! objectGUID; вторая доставка не трогает выполняющуюся операцию; согласование создания и смены владельца, отказ;
//! ресурс «Запроса доступа» с новой группой ждёт её создания и включается сам, при отказе — включается вручную;
//! согласовать некому — отказ.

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
    let name = format!("pult_dirgroups_{}", std::process::id());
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

/// URL-кодирование значения параметра (DN с кириллицей, запятыми и пробелами).
fn enc(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn groups_acceptance() {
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

    let group_ou = format!("OU=Groups,OU=Pult,{BASE_DN}");
    let sales_ou = format!("OU=Sales,{group_ou}");
    let dir = Directory::new(vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("eng2", "Группов", "Второй", 3),
        FakeUser::person("eng3", "Согласов", "Третий", 4),
        FakeUser::person("ivanov", "Иванов", "Иван", 10),
        FakeUser::person("petrov", "Петров", "Пётр", 11),
        FakeUser::person("boss", "Боссов", "Босс", 12).protected(),
    ]);
    dir.add_ou(&group_ou);
    dir.add_ou(&sales_ou);
    let sklad = dir.add_group_in("Склад", &group_ou, &["petrov"]);
    let empty = dir.add_group_in("Пустая", &group_ou, &[]);
    let primary = dir.add_group_in("Основная", &group_ou, &[]);
    dir.set_primary_group("ivanov", "Основная");
    let used = dir.add_group_in("Ресурсная", &group_ou, &[]);
    let mirrored_only = dir.add_group_in("Зеркальная", &group_ou, &[]);
    let interrupted = dir.add_group_in("Прерванная", &group_ou, &[]);
    let pending_dn = dir.add_group_in("Ожидающая", &group_ou, &[]);
    // Обычная на вид группа в OU групп, вложенная в Domain Admins.
    dir.add_privileged_group("Domain Admins", 512);
    let nested_admins = dir.add_group_in("Админы-OU", &group_ou, &[]);
    dir.nest_group("Domain Admins", "Админы-OU");
    // Группа вне OU групп (OU=Groups,DC=pult,DC=test).
    dir.add_group("Чужая", &[]);
    let outside = Directory::group_dn("Чужая");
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
            files_dir: std::env::temp_dir().join(format!("pult-dirgroups-{}", std::process::id())),
        },
    };
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .merge(<CoreModule as Module<St>>::routes(&CoreModule))
        .merge(<PeopleModule as Module<St>>::routes(&PeopleModule))
        .merge(<HelpdeskModule as Module<St>>::routes(&HelpdeskModule))
        .merge(<DirectoryModule as Module<St>>::routes(&DirectoryModule))
        .split_for_parts();
    let app: Router = router.with_state(st.clone());
    let run = |op: &Value| {
        let core = st.core.clone();
        let op: Uuid = op["id"].as_str().unwrap().parse().unwrap();
        async move { pult_helpdesk::access::run_operation(&core, op, false).await.unwrap() }
    };
    let try_run = |op: &Value| {
        let core = st.core.clone();
        let op: Uuid = op["id"].as_str().unwrap().parse().unwrap();
        async move { pult_helpdesk::access::run_operation(&core, op, false).await }
    };
    let adds = || dc.stats.adds.load(Ordering::Relaxed);
    let deletes = || dc.stats.deletes.load(Ordering::Relaxed);

    let mut admin = Browser::login(&app, "admin").await;
    let (code, s) = admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
    assert_eq!(code, StatusCode::OK, "{s}");
    let mut eng1 = Browser::login(&app, "eng1").await;
    let mut eng2 = Browser::login(&app, "eng2").await;
    let mut eng3 = Browser::login(&app, "eng3").await;
    let one = |sql: &'static str, login: &'static str| {
        let pool = pool.clone();
        async move {
            let id: Uuid = sqlx::query_scalar(sql).bind(login).fetch_one(&pool).await.unwrap();
            id
        }
    };
    const USER: &str =
        "SELECT u.id FROM users u JOIN ad_accounts a ON a.id = u.ad_account_id WHERE a.sam_account_name = $1";
    const PERSON: &str =
        "SELECT p.id FROM persons p JOIN ad_accounts a ON a.id = p.ad_account_id WHERE a.sam_account_name = $1";
    const ACCOUNT: &str = "SELECT id FROM ad_accounts WHERE sam_account_name = $1";
    let (u1, u2, u3) = (one(USER, "eng1").await, one(USER, "eng2").await, one(USER, "eng3").await);
    sqlx::query("INSERT INTO roles (code, name) VALUES ('group_admin', 'Группы AD')").execute(&pool).await.unwrap();
    let (code, b) = admin
        .put(
            "/api/admin/roles/group_admin/permissions",
            json!({"permissions": ["directory.group.manage", "directory.account.view"]}),
        )
        .await;
    assert!(code.is_success(), "{b}");
    for (u, roles) in
        [(u1, json!(["engineer"])), (u2, json!(["engineer", "group_admin"])), (u3, json!(["engineer", "group_admin"]))]
    {
        let (code, b) = admin.put(&format!("/api/admin/users/{u}/roles"), json!({"roles": roles})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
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
    let audit = |action: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Value>("SELECT details FROM audit_log WHERE action = $1 ORDER BY id DESC LIMIT 1")
                .bind(action)
                .fetch_optional(&pool)
                .await
                .unwrap()
                .unwrap_or(Value::Null)
        }
    };
    let ivanov_dn: String = sqlx::query_scalar("SELECT dn FROM ad_accounts WHERE sam_account_name = 'ivanov'")
        .fetch_one(&pool)
        .await
        .unwrap();

    let mut n = 0;
    let mut key = move || {
        n += 1;
        format!("groups-test-{n}")
    };
    let create = |group: Value, key: String| json!({"group": group, "basis": "Новая группа", "idempotency_key": key, "confirm": true});

    // --- Без «OU для групп» — операции недоступны; встроенный контейнер — отказ ---
    let kassa = json!({"ou": group_ou, "name": "Касса", "sam": "Kassa", "category": "security", "scope": "domain_local",
                       "description": "Кассиры", "managed_by": ivanov_dn});
    let (code, e) = eng2.post("/api/directory/groups", create(kassa.clone(), key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("writer_not_configured")), "{e}");
    let settings = |group_ous: Value, approval: bool| {
        json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS,
               "user_ous": [format!("OU=Users,{BASE_DN}")], "groups": [],
               "group_ous": group_ous, "group_create_requires_approval": approval})
    };
    let (code, cfg) = admin.put("/api/admin/directory", settings(json!([]), false)).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    let (code, e) = eng2.post("/api/directory/groups", create(kassa.clone(), key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("groups_not_configured")), "{e}");
    let (code, e) = admin.put("/api/admin/directory", settings(json!([format!("CN=Users,{BASE_DN}")]), false)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "встроенный контейнер: {e}");
    let (code, cfg) = admin.put("/api/admin/directory", settings(json!([group_ou]), false)).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    assert_eq!(
        (cfg["group_ous"].clone(), cfg["group_create_requires_approval"].as_bool()),
        (json!([group_ou]), Some(false))
    );
    let (code, opts) = eng2.get("/api/directory/group-options").await;
    assert_eq!(code, StatusCode::OK, "{opts}");
    assert_eq!((opts["ous"].clone(), opts["requires_approval"].as_bool()), (json!([group_ou]), Some(false)));
    let (code, _) = eng1.get("/api/directory/group-options").await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, _) = eng1.post("/api/directory/groups", create(kassa.clone(), key())).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "без directory.group.manage");

    // --- Проверка формы и имён ---
    for (bad, what) in [
        (json!({"ou": group_ou, "name": "Кас\u{200B}са"}), "невидимый символ"),
        (json!({"ou": group_ou, "name": "Касса", "sam": "Kas@sa"}), "символ sAMAccountName"),
        (json!({"ou": group_ou, "name": "Касса", "scope": "universal"}), "универсальная"),
        (json!({"ou": format!("OU=Other,{BASE_DN}"), "name": "Касса"}), "OU вне области"),
        (json!({"ou": group_ou, "name": "Касса", "managed_by": "CN=Нет такого,DC=pult,DC=test"}), "владелец"),
        (json!({"ou": group_ou, "name": "Новая", "sam": "Склад"}), "sAMAccountName занят"),
        (json!({"ou": group_ou, "name": "Склад", "sam": "Sklad2"}), "cn занят в OU"),
        (json!({"ou": sales_ou, "name": "Пустая", "sam": "Pustaya2"}), "cn занят в домене (другая OU)"),
        (json!({"ou": group_ou, "name": "Иван", "sam": "ivanov"}), "sAMAccountName учётки"),
    ] {
        let (code, e) = eng2.post("/api/directory/groups", create(bad, key())).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{what}: {e}");
    }
    assert_eq!(adds(), 0);

    // --- Создание: без согласования, тип и область, описание, владелец; зеркало — сразу ---
    let k = key();
    let (code, op) = eng2.post("/api/directory/groups", create(kassa.clone(), k.clone())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op}");
    assert_eq!(
        (op["status"].as_str(), op["kind"].as_str(), op["login"].as_str()),
        (Some("queued"), Some("group.create"), Some("Kassa"))
    );
    let done = run(&op).await;
    assert_eq!((done["status"].as_str(), done["verified"].as_bool()), (Some("done"), Some(true)), "{done}");
    assert_eq!(adds(), 1);
    let kassa_dn = format!("CN=Касса,{group_ou}");
    assert_eq!(done["created_dn"], json!(kassa_dn));
    let g = dir.group("Касса").expect("группа в AD");
    assert_eq!((g.sam.as_str(), g.group_type), ("Kassa", -2_147_483_644), "локальная в домене группа безопасности");
    assert_eq!((g.description.as_deref(), g.managed_by.as_deref()), (Some("Кассиры"), Some(ivanov_dn.as_str())));
    let mirrored: (String, bool) =
        sqlx::query_as("SELECT sam_account_name, is_missing FROM ad_groups WHERE object_guid = $1::uuid")
            .bind(g.guid_string())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(mirrored, ("Kassa".to_string(), false));
    // Повтор запроса с тем же ключом — та же операция, второй группы нет.
    let (code, again) = eng2.post("/api/directory/groups", create(kassa.clone(), k)).await;
    assert_eq!((code, again["id"].clone()), (StatusCode::ACCEPTED, op["id"].clone()));
    assert_eq!(run(&op).await["status"], "done");
    assert_eq!(adds(), 1);
    let (code, e) = eng2.post("/api/directory/groups", create(kassa.clone(), key())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "имя уже занято созданной группой: {e}");

    // --- Повтор после прерванной попытки: группа, созданная ею, — та же, дубля нет ---
    let (code, op2) =
        eng2.post("/api/directory/groups", create(json!({"ou": group_ou, "name": "Склад-2"}), key())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op2}");
    // Как будто прошлая попытка успела записать группу и запомнить её objectGUID, а потом сервер остановился.
    dir.add_group_in("Склад-2", &group_ou, &[]);
    let guid = dir.group("Склад-2").unwrap().guid_string();
    sqlx::query("UPDATE directory_operations SET status = 'running', created_guid = $2 WHERE id = $1::uuid")
        .bind(id(&op2))
        .bind(&guid)
        .execute(&pool)
        .await
        .unwrap();
    let failed = run(&op2).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(failed["error"].as_str().unwrap().contains("прервалось"), "{failed}");
    let (code, e) = eng1.post(&format!("/api/directory/operations/{}/retry", id(&op2)), json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "повторяет запросивший или администратор каталога: {e}");
    let (code, r) = eng2.post(&format!("/api/directory/operations/{}/retry", id(&op2)), json!({})).await;
    assert_eq!((code, r["status"].as_str()), (StatusCode::ACCEPTED, Some("queued")), "{r}");
    let done2 = run(&op2).await;
    assert_eq!((done2["status"].as_str(), done2["changed"].as_bool()), (Some("done"), Some(false)), "{done2}");
    assert_eq!(adds(), 1, "повтор не создал вторую группу");
    assert_eq!(dir.groups().iter().filter(|g| g.cn == "Склад-2").count(), 1);
    assert!(audit("directory.group.create_retry").await.is_object());
    // Чужой объект по тому же DN (появился после запроса, другого типа) не трогается.
    let (code, op3) = eng2
        .post(
            "/api/directory/groups",
            create(json!({"ou": group_ou, "name": "Склад-3", "category": "distribution"}), key()),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op3}");
    dir.add_group_in("Склад-3", &group_ou, &[]);
    let r3 = run(&op3).await;
    assert_eq!(r3["status"], "failed", "{r3}");
    assert!(r3["error"].as_str().unwrap().contains("не создана"), "{r3}");
    assert_eq!(adds(), 1);
    // objectGUID не запомнен (сбой сразу после add): группа с тем же DN, именем и типом — своя, второй нет.
    let (code, op4) =
        eng2.post("/api/directory/groups", create(json!({"ou": group_ou, "name": "Склад-4"}), key())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op4}");
    dir.add_group_in("Склад-4", &group_ou, &[]);
    let r4 = run(&op4).await;
    assert_eq!((r4["status"].as_str(), r4["changed"].as_bool()), (Some("done"), Some(false)), "{r4}");
    assert_eq!(r4["after"]["guid"], json!(dir.group("Склад-4").unwrap().guid_string()), "{r4}");
    let saved: Option<String> = sqlx::query_scalar("SELECT created_guid FROM directory_operations WHERE id = $1::uuid")
        .bind(id(&op4))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(saved, Some(dir.group("Склад-4").unwrap().guid_string()), "objectGUID теперь запомнен");
    assert_eq!(adds(), 1);
    // Вторая доставка задачи, пока первая ещё выполняется: операцию не трогает, задача повторится.
    let (code, op5) =
        eng2.post("/api/directory/groups", create(json!({"ou": group_ou, "name": "Склад-5"}), key())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op5}");
    sqlx::query("UPDATE directory_operations SET status = 'running', started_at = now() WHERE id = $1::uuid")
        .bind(id(&op5))
        .execute(&pool)
        .await
        .unwrap();
    assert!(try_run(&op5).await.is_err(), "ещё выполняется — повтор позже");
    let st5: String = sqlx::query_scalar("SELECT status FROM directory_operations WHERE id = $1::uuid")
        .bind(id(&op5))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(st5, "running");
    sqlx::query("UPDATE directory_operations SET status = 'queued' WHERE id = $1::uuid")
        .bind(id(&op5))
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(run(&op5).await["status"], "done");
    assert_eq!(adds(), 2);

    // --- Изменение: описание и владелец, аудит «было/стало» ---
    let update = |dn: &str, body: Value, key: String| {
        let mut b = json!({"dn": dn, "basis": "Уточнили описание", "idempotency_key": key, "confirm": true});
        b.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        b
    };
    let (code, up) = eng2
        .post(
            "/api/directory/groups/update",
            update(&kassa_dn, json!({"description": "Кассиры и старшие", "managed_by": ""}), key()),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{up}");
    let up = run(&up).await;
    assert_eq!((up["status"].as_str(), up["changed"].as_bool()), (Some("done"), Some(true)), "{up}");
    assert_eq!(
        (up["before"]["description"].as_str(), up["after"]["description"].as_str()),
        (Some("Кассиры"), Some("Кассиры и старшие"))
    );
    assert_eq!(
        (up["before"]["managed_by"].as_str(), up["after"]["managed_by"].as_str()),
        (Some(ivanov_dn.as_str()), Some(""))
    );
    let g = dir.group("Касса").unwrap();
    assert_eq!((g.description.as_deref(), g.managed_by.as_deref()), (Some("Кассиры и старшие"), None));
    let a = audit("directory.group.update").await;
    assert_eq!(
        (a["before"]["description"].as_str(), a["after"]["description"].as_str()),
        (Some("Кассиры"), Some("Кассиры и старшие")),
        "{a}"
    );
    let (code, e) = eng2.post("/api/directory/groups/update", update(&kassa_dn, json!({}), key())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "нечего менять: {e}");
    let (code, e) =
        eng2.post("/api/directory/groups/update", update(&nested_admins, json!({"description": "x"}), key())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "привилегированная по вложенности: {e}");
    assert!(e["message"].as_str().unwrap_or_default().contains("привилегированная"), "{e}");
    let (code, e) =
        eng2.post("/api/directory/groups/update", update(&outside, json!({"description": "x"}), key())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "вне OU групп: {e}");

    // --- Состав: группа в OU групп разрешена; добавить — сотрудника, убрать — учётку со страницы группы ---
    let ivanov_person = one(PERSON, "ivanov").await;
    let ivanov_account = one(ACCOUNT, "ivanov").await;
    let member_op = |kind: &str, target: Value, group: &str, key: String| {
        let mut b =
            json!({"kind": kind, "group_dn": group, "basis": "Состав группы", "idempotency_key": key, "confirm": true});
        b.as_object_mut().unwrap().extend(target.as_object().unwrap().clone());
        b
    };
    let (code, acc) = admin.get(&format!("/api/directory/persons/{ivanov_person}/account")).await;
    assert_eq!(code, StatusCode::OK, "{acc}");
    assert!(acc["addable_groups"].as_array().unwrap().contains(&json!(kassa_dn)), "группа OU групп — в списке: {acc}");
    assert!(!acc["addable_groups"].as_array().unwrap().contains(&json!(outside)), "{acc}");
    let (code, add) = admin
        .post(
            "/api/directory/operations",
            member_op("group.add_member", json!({"person_id": ivanov_person}), &kassa_dn, key()),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{add}");
    assert_eq!(run(&add).await["status"], "done");
    assert!(dir.members("Касса").contains(&ivanov_dn));
    let (code, priv_add) = admin
        .post(
            "/api/directory/operations",
            member_op("group.add_member", json!({"person_id": ivanov_person}), &nested_admins, key()),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{priv_add}");
    let r = run(&priv_add).await;
    assert_eq!(r["status"], "failed", "привилегированная группа — запись отклонена: {r}");
    assert!(dir.members("Админы-OU").is_empty());
    let (code, e) = admin
        .post(
            "/api/directory/operations",
            member_op("group.add_member", json!({"person_id": ivanov_person}), &outside, key()),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN, "группа вне области: {e}");

    // --- Список, группа, участники из зеркала ---
    let (code, _) = eng1.post("/api/directory/groups/refresh", json!({})).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "обновить из AD — только с правом управлять группами");
    let (code, r) = eng2.post("/api/directory/groups/refresh", json!({})).await;
    assert_eq!((code, r["refreshed"].as_bool()), (StatusCode::OK, Some(true)), "{r}");
    let (code, r) = eng2.post("/api/directory/groups/refresh", json!({})).await;
    assert_eq!((code, r["refreshed"].as_bool()), (StatusCode::OK, Some(false)), "не чаще раза в 30 секунд: {r}");
    let (code, list) = eng1.get("/api/directory/groups").await;
    assert_eq!(code, StatusCode::OK, "{list}");
    let names: Vec<&str> = list.as_array().unwrap().iter().map(|g| g["cn"].as_str().unwrap()).collect();
    for want in ["Касса", "Склад", "Пустая", "Основная", "Ресурсная", "Админы-OU"]
    {
        assert!(names.contains(&want), "{want} в списке: {names:?}");
    }
    assert!(!names.contains(&"Чужая"), "группы вне OU групп и не разрешённые — не в списке");
    let (code, list) = eng2.get(&format!("/api/directory/groups?q={}", enc("касс"))).await;
    assert_eq!((code, list.as_array().map(Vec::len)), (StatusCode::OK, Some(1)), "{list}");
    let (code, gv) = eng2.get(&format!("/api/directory/groups/one?dn={}", enc(&kassa_dn))).await;
    assert_eq!(code, StatusCode::OK, "{gv}");
    assert_eq!(
        (gv["member_count"].as_i64(), gv["can_manage"].as_bool(), gv["allowed"].as_bool()),
        (Some(1), Some(true), Some(true)),
        "{gv}"
    );
    assert_eq!((gv["category"].as_str(), gv["scope"].as_str()), (Some("security"), Some("domain_local")));
    assert!(gv["operations"].as_array().unwrap().len() >= 2, "операции над группой: {gv}");
    let (code, gv) = eng2.get(&format!("/api/directory/groups/one?dn={}", enc(&nested_admins))).await;
    assert_eq!(code, StatusCode::OK, "{gv}");
    assert_eq!(
        (gv["privileged"].as_bool(), gv["can_manage"].as_bool(), gv["allowed"].as_bool()),
        (Some(true), Some(false), Some(false)),
        "{gv}"
    );
    let (_, m) = eng2.get(&format!("/api/directory/groups/members?dn={}", enc(&nested_admins))).await;
    assert_eq!(m["total"].as_i64(), Some(0), "состав привилегированной не показывается: {m}");
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ad_group_members m JOIN ad_groups g ON g.id = m.group_id WHERE g.cn = 'Админы-OU'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, 0, "и не хранится");
    // Группа вне области (в том числе Domain Admins) — отказ, в зеркало не пишется.
    for dn in [outside.clone(), Directory::group_dn("Domain Admins")] {
        let (code, gv) = eng1.get(&format!("/api/directory/groups/one?dn={}", enc(&dn))).await;
        assert_eq!((code, gv["error"].as_str()), (StatusCode::FORBIDDEN, Some("group_out_of_scope")), "{dn}: {gv}");
        let (code, m) = eng1.get(&format!("/api/directory/groups/members?dn={}", enc(&dn))).await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{dn}: {m}");
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM ad_groups WHERE lower(dn) = lower($1)")
            .bind(&dn)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "{dn} не в зеркале");
    }
    let (code, gv) = eng2.get(&format!("/api/directory/groups/one?dn={}", enc(&sklad))).await;
    assert_eq!(code, StatusCode::OK, "{gv}");
    let (code, m) = eng2.get(&format!("/api/directory/groups/members?dn={}", enc(&sklad))).await;
    assert_eq!((code, m["total"].as_i64()), (StatusCode::OK, Some(1)), "{m}");
    assert_eq!(
        (m["items"][0]["login"].as_str(), m["items"][0]["kind"].as_str(), m["items"][0]["in_zone"].as_bool()),
        (Some("petrov"), Some("user"), Some(true)),
        "{m}"
    );
    let (_, m) = eng2.get(&format!("/api/directory/groups/members?dn={}&q=zzz", enc(&sklad))).await;
    assert_eq!(m["total"].as_i64(), Some(0));
    let (_, m) = eng2
        .get(&format!("/api/directory/groups/members?dn={}&q={}&limit=1&offset=0", enc(&kassa_dn), enc("иван")))
        .await;
    assert_eq!((m["total"].as_i64(), m["items"].as_array().map(Vec::len)), (Some(1), Some(1)), "{m}");
    let (code, p) = eng2.get(&format!("/api/directory/principals?q={}", enc("Касс"))).await;
    assert_eq!(code, StatusCode::OK, "{p}");
    assert!(p.as_array().unwrap().iter().any(|x| x["dn"] == json!(kassa_dn) && x["kind"] == "group"), "{p}");
    // Владелец — не привилегированная учётка (adminCount = 1) и не привилегированная группа.
    let boss_dn: String = sqlx::query_scalar("SELECT dn FROM ad_accounts WHERE sam_account_name = 'boss'")
        .fetch_one(&pool)
        .await
        .unwrap();
    for owner in [boss_dn.clone(), nested_admins.clone()] {
        let (code, e) = eng2
            .post(
                "/api/directory/groups",
                create(json!({"ou": group_ou, "name": "Владелец", "managed_by": owner}), key()),
            )
            .await;
        assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("privileged_owner")), "{owner}: {e}");
        let (code, e) =
            eng2.post("/api/directory/groups/update", update(&kassa_dn, json!({"managed_by": owner}), key())).await;
        assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("privileged_owner")), "{owner}: {e}");
    }
    // Убрать со страницы группы — по учётке.
    let (code, rm) = admin
        .post(
            "/api/directory/operations",
            member_op("group.remove_member", json!({"account_id": ivanov_account}), &kassa_dn, key()),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{rm}");
    assert_eq!(run(&rm).await["status"], "done");
    assert!(dir.members("Касса").is_empty());
    let (_, m) = eng2.get(&format!("/api/directory/groups/members?dn={}", enc(&kassa_dn))).await;
    assert_eq!(m["total"].as_i64(), Some(0), "зеркало обновлено сразу: {m}");

    // --- Удаление: непустая, основная, используемая ресурсом — отказ ---
    let delete =
        |dn: &str, key: String| json!({"dn": dn, "basis": "Не нужна", "idempotency_key": key, "confirm": true});
    let (code, e) = eng2.post("/api/directory/groups/delete", delete(&sklad, key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("group_not_empty")), "{e}");
    let (code, e) = eng2.post("/api/directory/groups/delete", delete(&primary, key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("group_primary")), "{e}");
    assert!(e["message"].as_str().unwrap().contains("ivanov"), "{e}");
    let (code, r) = admin
        .post(
            "/api/admin/helpdesk/access/resources",
            json!({"kind": "ad_group", "name": "Ресурсная папка", "group_dn": used.replace(',', " , ").to_uppercase(),
                   "owner_id": ivanov_person}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{r}");
    let (code, e) = eng2.post("/api/directory/groups/delete", delete(&used, key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("group_in_use")), "{e}");
    assert!(e["message"].as_str().unwrap().contains("Ресурсная папка"), "{e}");
    let (code, e) = eng2.post("/api/directory/groups/delete", delete(&nested_admins, key())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "привилегированная: {e}");
    assert_eq!(deletes(), 0);

    // --- Удаление пустой — только через согласование вторым человеком ---
    let (code, del) = eng2.post("/api/directory/groups/delete", delete(&empty, key())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{del}");
    assert_eq!((del["status"].as_str(), del["approval"].as_str()), (Some("approval"), Some("pending")), "{del}");
    assert_eq!(run(&del).await["status"], "approval", "до согласования ничего не удаляется");
    assert!(notified(u3, "directory.group_approval").await);
    assert!(!notified(u2, "directory.group_approval").await, "запросившему — нет");
    let delid = id(&del);
    let (code, e) = eng2.post(&format!("/api/directory/operations/{delid}/decision"), json!({"approve": true})).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("own_operation")), "{e}");
    let (code, _) = eng1.post(&format!("/api/directory/operations/{delid}/decision"), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, list) = eng3.get("/api/directory/approvals").await;
    assert_eq!(code, StatusCode::OK, "{list}");
    assert!(list.as_array().unwrap().iter().any(|o| o["id"] == del["id"]), "{list}");
    let (code, d) = eng3.post(&format!("/api/directory/operations/{delid}/decision"), json!({"approve": true})).await;
    assert_eq!((code, d["status"].as_str()), (StatusCode::OK, Some("queued")), "{d}");
    assert!(notified(u2, "directory.group_approval_decided").await);
    let gone = run(&del).await;
    assert_eq!((gone["status"].as_str(), gone["verified"].as_bool()), (Some("done"), Some(true)), "{gone}");
    assert_eq!(deletes(), 1);
    assert!(dir.group("Пустая").is_none());
    let a = audit("directory.group.delete").await;
    for field in ["dn", "sam", "category", "scope", "description", "managed_by", "sid"] {
        assert!(a["deleted"].get(field).is_some(), "в аудите удалённой группы есть {field}: {a}");
    }
    assert!(a["deleted"]["sid"].as_str().unwrap().starts_with("S-1-5-21-"), "{a}");
    let missing: bool = sqlx::query_scalar("SELECT is_missing FROM ad_groups WHERE lower(dn) = lower($1)")
        .bind(&empty)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(missing);

    // --- Ожидающая операция с составом — группа используется ---
    let (code, pend) = admin
        .post(
            "/api/directory/operations",
            member_op("group.add_member", json!({"person_id": ivanov_person}), &pending_dn, key()),
        )
        .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{pend}");
    let (code, e) = eng2.post("/api/directory/groups/delete", delete(&pending_dn, key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("group_in_use")), "{e}");
    assert!(e["message"].as_str().unwrap().contains("операции"), "{e}");

    // --- AD вернул пустой состав, а в зеркале участники есть — отказ ---
    sqlx::query(
        "INSERT INTO ad_group_members (group_id, dn) SELECT id, $1 FROM ad_groups WHERE object_guid = $2::uuid",
    )
    .bind(&ivanov_dn)
    .bind(dir.group("Зеркальная").unwrap().guid_string())
    .execute(&pool)
    .await
    .unwrap();
    let (code, e) = eng2.post("/api/directory/groups/delete", delete(&mirrored_only, key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("group_not_empty")), "{e}");
    assert!(e["message"].as_str().unwrap().contains("member"), "{e}");

    // --- Удаление, прерванное после записи: группы по objectGUID нет — «выполнена» со снимком из запроса ---
    let (code, del2) = eng2.post("/api/directory/groups/delete", delete(&interrupted, key())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{del2}");
    let (code, d) =
        eng3.post(&format!("/api/directory/operations/{}/decision", id(&del2)), json!({"approve": true})).await;
    assert_eq!((code, d["status"].as_str()), (StatusCode::OK, Some("queued")), "{d}");
    dir.remove_group("Прерванная");
    sqlx::query("UPDATE directory_operations SET status = 'running', started_at = now() WHERE id = $1::uuid")
        .bind(id(&del2))
        .execute(&pool)
        .await
        .unwrap();
    assert!(try_run(&del2).await.is_err(), "до тайм-аута итог настоящего выполнения не трогаем");
    sqlx::query("UPDATE directory_operations SET started_at = now() - interval '10 minutes' WHERE id = $1::uuid")
        .bind(id(&del2))
        .execute(&pool)
        .await
        .unwrap();
    let fin = run(&del2).await;
    assert_eq!((fin["status"].as_str(), fin["verified"].as_bool()), (Some("done"), Some(true)), "{fin}");
    assert_eq!(deletes(), 1, "повторного удаления нет");
    let a = audit("directory.group.delete").await;
    assert_eq!(a["deleted"]["sam"].as_str(), Some("Прерванная"), "{a}");

    // --- Создание через согласование: отказ согласующего ---
    let (code, _) = admin.put("/api/admin/directory", settings(json!([group_ou]), true)).await;
    assert_eq!(code, StatusCode::OK);
    let (code, op4) =
        eng2.post("/api/directory/groups", create(json!({"ou": group_ou, "name": "Согласуемая"}), key())).await;
    assert_eq!((code, op4["status"].as_str()), (StatusCode::ACCEPTED, Some("approval")), "{op4}");
    let (code, e) =
        eng2.post("/api/directory/groups", create(json!({"ou": group_ou, "name": "Согласуемая"}), key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("already_requested")), "{e}");
    let (code, d) = eng3
        .post(
            &format!("/api/directory/operations/{}/decision", id(&op4)),
            json!({"approve": false, "comment": "Не нужна"}),
        )
        .await;
    assert_eq!(
        (code, d["status"].as_str(), d["approval"].as_str()),
        (StatusCode::OK, Some("failed"), Some("rejected")),
        "{d}"
    );
    assert!(d["error"].as_str().unwrap().contains("отклонено"), "{d}");
    let (code, e) = eng2.post(&format!("/api/directory/operations/{}/retry", id(&op4)), json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "отклонённое не повторяется: {e}");
    // Смена владельца — через согласование (по той же настройке), описание — сразу.
    let (code, own) =
        eng2.post("/api/directory/groups/update", update(&kassa_dn, json!({"managed_by": ivanov_dn}), key())).await;
    assert_eq!((code, own["status"].as_str()), (StatusCode::ACCEPTED, Some("approval")), "{own}");
    let (code, desc) =
        eng2.post("/api/directory/groups/update", update(&kassa_dn, json!({"description": "Касса"}), key())).await;
    assert_eq!((code, desc["status"].as_str()), (StatusCode::ACCEPTED, Some("queued")), "{desc}");
    assert_eq!(run(&desc).await["status"], "done");
    let (code, d) =
        eng3.post(&format!("/api/directory/operations/{}/decision", id(&own)), json!({"approve": true})).await;
    assert_eq!((code, d["status"].as_str()), (StatusCode::OK, Some("queued")), "{d}");
    assert_eq!(run(&own).await["status"], "done");
    assert_eq!(dir.group("Касса").unwrap().managed_by.as_deref(), Some(ivanov_dn.as_str()));
    assert!(audit("directory.group.update_approved").await.is_object());
    assert_eq!(adds(), 2);

    // --- Ресурс «Запроса доступа» с новой группой: одним шагом, ждёт создания и включается сам ---
    let (code, res) = admin
        .post(
            "/api/admin/helpdesk/access/resources",
            json!({"kind": "ad_group", "name": "Касса — доступ", "owner_id": ivanov_person,
                   "new_group": {"ou": group_ou, "name": "Касса-доступ", "description": "Доступ к кассе"}}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{res}");
    assert_eq!(
        (res["is_active"].as_bool(), res["group_operation_status"].as_str()),
        (Some(false), Some("approval")),
        "{res}"
    );
    let planned = format!("CN=Касса-доступ,{group_ou}");
    assert_eq!(res["group_dn"], json!(planned));
    let resid = id(&res);
    let mut active = res.clone();
    active["is_active"] = json!(true);
    let (code, e) = admin.put(&format!("/api/admin/helpdesk/access/resources/{resid}"), active).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("group_pending")), "{e}");
    let gop = res["group_operation_id"].as_str().unwrap().to_string();
    let (code, d) = eng2.post(&format!("/api/directory/operations/{gop}/decision"), json!({"approve": true})).await;
    assert_eq!((code, d["status"].as_str()), (StatusCode::OK, Some("queued")), "{d}");
    assert_eq!(run(&json!({"id": gop})).await["status"], "done");
    assert_eq!(adds(), 3);
    let (_, list) = admin.get("/api/admin/helpdesk/access/resources").await;
    let r = list.as_array().unwrap().iter().find(|r| r["id"] == json!(resid)).cloned().unwrap();
    assert_eq!(
        (r["is_active"].as_bool(), r["group_dn"].clone(), r["group_operation_status"].as_str()),
        (Some(true), json!(planned), Some("done")),
        "{r}"
    );

    // --- Создание группы ресурса отклонено: ресурс можно включить вручную ---
    let (code, res2) = admin
        .post(
            "/api/admin/helpdesk/access/resources",
            json!({"kind": "ad_group", "name": "Отклонённый доступ", "owner_id": ivanov_person,
                   "new_group": {"ou": group_ou, "name": "Отклонённая"}}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{res2}");
    let gop2 = res2["group_operation_id"].as_str().unwrap().to_string();
    let (code, d) = eng2.post(&format!("/api/directory/operations/{gop2}/decision"), json!({"approve": false})).await;
    assert_eq!((code, d["approval"].as_str()), (StatusCode::OK, Some("rejected")), "{d}");
    let mut on = res2.clone();
    on["is_active"] = json!(true);
    let (code, r) = admin.put(&format!("/api/admin/helpdesk/access/resources/{}", id(&res2)), on).await;
    assert_eq!((code, r["is_active"].as_bool()), (StatusCode::OK, Some(true)), "{r}");

    // --- Владелец стал привилегированным между запросом и записью — отказ перед записью ---
    let petrov_dn: String = sqlx::query_scalar("SELECT dn FROM ad_accounts WHERE sam_account_name = 'petrov'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (code, op6) = eng2
        .post(
            "/api/directory/groups",
            create(json!({"ou": group_ou, "name": "Петрова", "managed_by": petrov_dn}), key()),
        )
        .await;
    assert_eq!((code, op6["status"].as_str()), (StatusCode::ACCEPTED, Some("approval")), "{op6}");
    let (code, _) =
        eng3.post(&format!("/api/directory/operations/{}/decision", id(&op6)), json!({"approve": true})).await;
    assert_eq!(code, StatusCode::OK);
    dir.protect("petrov");
    let r6 = run(&op6).await;
    assert_eq!(r6["status"], "failed", "{r6}");
    assert!(r6["error"].as_str().unwrap().contains("привилегированная"), "{r6}");
    assert!(dir.group("Петрова").is_none());

    // --- Согласовать некому: право управлять группами — только у запросившего ---
    for u in [u2, u3] {
        let (code, b) = admin.put(&format!("/api/admin/users/{u}/roles"), json!({"roles": ["engineer"]})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
    dir.add_group_in("Ещё-пустая", &group_ou, &[]);
    let (code, e) =
        admin.post("/api/directory/groups/delete", delete(&format!("CN=Ещё-пустая,{group_ou}"), key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("no_approver")), "{e}");
    let (code, e) =
        admin.post("/api/directory/groups", create(json!({"ou": group_ou, "name": "Без согласующих"}), key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("no_approver")), "{e}");
    assert_eq!((adds(), deletes()), (3, 1));
}
