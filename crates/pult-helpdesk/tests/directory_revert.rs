//! Откат операций каталога («Вернуть») и отчёт «Изменения AD» (ADR-0007, этап 5) на настоящей PostgreSQL и
//! поддельном DC. Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.
//!
//! Сценарий: откат каждого обратимого вида — добавление/удаление из группы (и откат отката), правка карточки
//! (вернуть «было»), флаги (срок действия — снова бессрочно), перенос (обратно), увольнение частичное (вернуть
//! только сделанное) и полное (`user.reinstate`: включить, группы, описание, обратно из архива; откат возврата —
//! новое увольнение через согласование), создание учётки (отключением),
//! создание группы (удалением через согласование), изменение группы. Необратимые (разблокировка, сброс пароля,
//! удаление группы) — отказ с причиной. Без права на обратный вид и вне области — 403; без права видеть операцию
//! — 404. Объект изменили вне Pult — различия и откат только с `confirm`. Двойной откат — отказ; повтор того же
//! запроса — та же операция. Отчёт: итоги, фильтры (период, кто, вид, OU с нормализацией DN, заявка), страницы,
//! права; CSV — экранирование и защита от формул, аудит выгрузки, предел выгрузки (после фильтра по OU).
//!
//! Защита отката: группа заменена (другой `objectGUID`), операция изменилась между чтением и записью, два отката
//! сразу, «Повторить» против отката, своя и служебная учётка и привилегированная группа — без различий в ответе,
//! группы ресурсов «Запроса доступа» не возвращаются, повтор возврата после сбоя, заявка — только с правом на неё.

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
    async fn raw(&mut self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, String, String) {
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
        req.extensions_mut().insert(ConnectInfo("10.0.0.5:5000".parse::<SocketAddr>().unwrap()));
        let resp = self.app.clone().oneshot(req).await.unwrap();
        for v in resp.headers().get_all(header::SET_COOKIE) {
            let s = v.to_str().unwrap();
            let (kv, _) = s.split_once(';').unwrap_or((s, ""));
            let (k, v) = kv.split_once('=').unwrap();
            self.cookies.insert(k.to_string(), v.to_string());
        }
        let status = resp.status();
        let ctype =
            resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, ctype, String::from_utf8(bytes).unwrap())
    }

    async fn send(&mut self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, _, text) = self.raw(method, uri, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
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
    let name = format!("pult_revert_{}", std::process::id());
    let mut c = PgConnection::connect(&url).await.expect("подключение");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .execute(&mut c)
        .await
        .expect("удаление старой базы");
    sqlx::query(&format!("CREATE DATABASE {name}")).execute(&mut c).await.expect("создание базы");
    let (base, _) = url.rsplit_once('/').unwrap();
    let pool = PgPool::connect(&format!("{base}/{name}")).await.expect("подключение к тестовой базе");
    numbered(&pool).await;
    Some(pool)
}

/// Миграции; номера операций, созданных до появления номеров, — по времени создания, новые — дальше.
async fn numbered(pool: &PgPool) {
    const NUMBERS: i64 = 20261211000000;
    let all = sqlx::migrate!("../../migrations");
    let before: Vec<_> = all.iter().filter(|m| m.version < NUMBERS).cloned().collect();
    sqlx::migrate::Migrator { migrations: before.into(), ..sqlx::migrate::Migrator::DEFAULT }
        .run(pool)
        .await
        .expect("миграции до номеров операций");
    let add =
        "INSERT INTO directory_operations (idempotency_key, kind, target_dn, basis, status, robot, params, created_at)
               SELECT 'robot:migration-' || g, 'group.update', 'CN=x,DC=x', 'x', 'done', true, '{}',
                      now() - make_interval(days => g) FROM generate_series($1, $2) g";
    sqlx::query(add).bind(1).bind(3).execute(pool).await.expect("операции до номеров");
    all.run(pool).await.expect("миграции");
    sqlx::query(add).bind(4).bind(4).execute(pool).await.expect("операция после");
    let keys: Vec<(i64, String)> = sqlx::query_as(
        "DELETE FROM directory_operations RETURNING number, substr(idempotency_key, length('robot:migration-') + 1)",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut keys: Vec<String> = keys.into_iter().map(|(n, k)| format!("{n}:{k}")).collect();
    keys.sort();
    assert_eq!(keys, ["1:3", "2:2", "3:1", "4:4"], "номер:сколько дней назад");
}

/// Значение параметра запроса: всё, кроме букв и цифр ASCII, — в `%XX`.
fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap_or_else(|| panic!("нет id: {v}")).to_string()
}

/// Очередь задач — так же, как её разбирает сервер: проход сценариев, шаги, операции каталога, робот.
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

#[test]
fn revert_acceptance() {
    // Приёмка длинная: в отладочной сборке её future не помещается в стек потока теста по умолчанию.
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

    let users_ou = format!("OU=Users,{BASE_DN}");
    let new_ou = format!("OU=New,{BASE_DN}");
    let fired = format!("OU=Fired,{BASE_DN}");
    let group_ou = format!("OU=Groups,OU=Pult,{BASE_DN}");
    let dir = Directory::new(vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("eng2", "Согласов", "Второй", 3),
        FakeUser::person("eng3", "Ограничен", "Третий", 4),
        FakeUser::person("rep", "Отчётов", "Роман", 5),
        FakeUser::person("ivanov", "Иванов", "Иван", 10),
        FakeUser::person("petrov", "Петров", "Пётр", 11),
        FakeUser::person("sidorov", "Сидоров", "Сидор", 12),
        FakeUser::person("kozlov", "Козлов", "Козьма", 13),
        FakeUser::person("fedorov", "Фёдоров", "Фёдор", 14),
        FakeUser::person("orlov", "Орлов", "Олег", 15),
        FakeUser::person("zaytsev", "Зайцев", "Захар", 16),
    ]);
    dir.add_ou(&new_ou);
    dir.add_ou(&group_ou);
    let sklad = dir.add_group_in("Склад", &group_ou, &["ivanov", "fedorov", "orlov"]);
    let buh = dir.add_group_in("Бухгалтерия", &group_ou, &["ivanov", "fedorov", "orlov"]);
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
        helpdesk: HelpdeskState { files_dir: std::env::temp_dir().join(format!("pult-revert-{}", std::process::id())) },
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
    let mut rep = Browser::login(&app, "rep").await;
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
    let (u1, u2, u3, u_rep) =
        (one(USER, "eng1").await, one(USER, "eng2").await, one(USER, "eng3").await, one(USER, "rep").await);
    let ivanov_p = one(PERSON, "ivanov").await.to_string();
    let petrov_p = one(PERSON, "petrov").await.to_string();
    let sidorov_p = one(PERSON, "sidorov").await.to_string();
    let kozlov_p = one(PERSON, "kozlov").await.to_string();
    let fedorov_p = one(PERSON, "fedorov").await.to_string();

    // Роли: полный набор каталога (без отчёта), ограниченная (видеть, добавлять в группы, включать), отчёт.
    for (code, name, perms) in [
        (
            "dirall",
            "Каталог",
            json!([
                "directory.account.view",
                "directory.group.add_member",
                "directory.group.remove_member",
                "directory.user.edit",
                "directory.user.flags",
                "directory.user.unlock",
                "directory.user.enable",
                "directory.user.reset_password",
                "directory.user.create",
                "directory.group.manage",
                "directory.user.move",
                "directory.user.restore",
                "directory.user.offboard"
            ]),
        ),
        (
            "limited",
            "Ограниченно",
            json!(["directory.account.view", "directory.group.add_member", "directory.user.enable"]),
        ),
        ("adreport", "Отчёт AD", json!(["directory.report"])),
    ] {
        sqlx::query("INSERT INTO roles (code, name) VALUES ($1, $2)")
            .bind(code)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
        let (c, b) = admin.put(&format!("/api/admin/roles/{code}/permissions"), json!({"permissions": perms})).await;
        assert!(c.is_success(), "{b}");
    }
    for (u, roles) in [
        (u1, json!(["engineer", "dirall"])),
        (u2, json!(["engineer", "dirall"])),
        (u3, json!(["limited"])),
        (u_rep, json!(["adreport"])),
    ] {
        let (code, b) = admin.put(&format!("/api/admin/users/{u}/roles"), json!({"roles": roles})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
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
    let mut n = 0;
    let mut key = move || {
        n += 1;
        format!("revert-test-{n}")
    };
    let body = |kind: &str, person: &str, extra: Value, key: String| {
        let mut b = json!({"kind": kind, "person_id": person, "basis": "Заявка сотрудника", "idempotency_key": key,
                           "confirm": true});
        if let (Some(o), Value::Object(e)) = (b.as_object_mut(), extra) {
            o.extend(e);
        }
        b
    };
    const OPS: &str = "/api/directory/operations";
    let revert = |op: &Value, key: String| {
        (format!("{OPS}/{}/revert", id(op)), json!({"idempotency_key": key, "confirm": null}))
    };
    let member = |cn: &'static str, sam: &'static str| {
        let dir = dir.clone();
        let dn = dir.user_dn(sam).unwrap();
        dir.members(cn).iter().any(|m| m.eq_ignore_ascii_case(&dn))
    };
    let user = |sam: &'static str| dir.snapshot().into_iter().find(|u| u.sam == sam).unwrap();

    // Архивной OU пока нет в AD: первое увольнение остановится на переносе (частичное).
    let settings = |user_ous: Value| {
        json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS, "user_ous": user_ous, "groups": [],
               "group_ous": [group_ou], "create_ous": [new_ou], "archive_ou": fired,
               "attributes": ["title", "department"], "create_requires_approval": false,
               "group_create_requires_approval": false})
    };
    let full_scope = json!([users_ou, new_ou]);
    let (code, cfg) = admin.put("/api/admin/directory", settings(full_scope.clone())).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");

    // Заявка — основание одной операции (фильтр отчёта по заявке).
    let (_, site) =
        admin.post("/api/admin/sites", json!({"name": "Офис А", "timezone": "Europe/Moscow", "is_active": true})).await;
    let site = id(&site);
    let (code, r) = admin.put(&format!("/api/admin/sites/{site}/engineers"), json!({"l1": [u1, u2], "l2": []})).await;
    assert!(code.is_success(), "{r}");
    let (_, cats) = admin.get("/api/helpdesk/categories").await;
    let (code, t) = admin
        .post(
            "/api/helpdesk/tickets",
            json!({"title": "Доступ к складу", "site_id": site, "category_id": cats[0]["id"]}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{t}");
    let ticket = t["number"].as_i64().unwrap();

    let run = |b: &mut Browser, kind: &str, person: &str, extra: Value, key: String| {
        let req = body(kind, person, extra, key);
        let mut b = Browser { app: b.app.clone(), cookies: b.cookies.clone() };
        let core = core.clone();
        async move {
            let (code, op) = b.post(OPS, req).await;
            assert!(code.is_success(), "{op}");
            pump(&core).await;
            let (_, v) = b.get(&format!("{OPS}/{}", id(&op))).await;
            v
        }
    };
    let get = |b: &mut Browser, op: &Value| {
        let mut b = Browser { app: b.app.clone(), cookies: b.cookies.clone() };
        let uri = format!("{OPS}/{}", id(op));
        async move { b.get(&uri).await.1 }
    };

    // --- Добавление в группу → откат удалением; повтор запроса — та же операция; двойной откат — отказ ---
    let add = run(&mut eng1, "group.add_member", &petrov_p, json!({"group_dn": sklad}), key()).await;
    assert_eq!((add["status"].as_str(), add["revertible"].as_bool()), (Some("done"), Some(true)), "{add}");
    assert!(member("Склад", "petrov"));
    let k = key();
    let (uri, mut b) = revert(&add, k);
    b["comment"] = json!("Добавили по ошибке");
    let (code, r) = eng1.post(&uri, b.clone()).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    let back = r["operation"].clone();
    assert_eq!(
        (back["kind"].as_str(), back["reverts"].as_str(), back["status"].as_str()),
        (Some("group.remove_member"), add["id"].as_str(), Some("queued")),
        "{r}"
    );
    let number = add["number"].as_i64().unwrap();
    assert_eq!(back["basis"], json!(format!("Откат операции №{number}: Добавили по ошибке")));
    assert_eq!(back["reverts_number"].as_i64(), Some(number));
    let (code, again) = eng1.post(&uri, b).await;
    assert_eq!(
        (code, again["operation"]["id"].clone()),
        (StatusCode::OK, back["id"].clone()),
        "повтор — та же: {again}"
    );
    let (code, e) = eng1.post(&uri, revert(&add, key()).1).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("already_reverted")), "{e}");
    let a = audit("directory.operation.revert_requested").await;
    assert_eq!((a["number"].as_i64(), a["revert_kind"].as_str()), (Some(number), Some("group.remove_member")), "{a}");
    pump(&core).await;
    assert!(!member("Склад", "petrov"), "откат убрал из группы");
    let v = get(&mut eng1, &add).await;
    assert_eq!((v["reverted_by"].clone(), v["revertible"].as_bool()), (back["id"].clone(), Some(false)), "{v}");
    // Откат отката — обычная операция: снова в группе.
    let back = get(&mut eng1, &back).await;
    assert_eq!((back["status"].as_str(), back["revertible"].as_bool()), (Some("done"), Some(true)), "{back}");
    let (uri, b) = revert(&back, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!((code, r["operation"]["kind"].as_str()), (StatusCode::OK, Some("group.add_member")), "{r}");
    pump(&core).await;
    assert!(member("Склад", "petrov"));

    // --- Правка карточки → вернуть «было» (незаполненный атрибут — очистить); основание с формулой ---
    let mut upd_body = body("user.update", &petrov_p, json!({"attributes": {"title": "Кладовщик"}}), key());
    upd_body["basis"] = json!("=HYPERLINK(\"http://example.com\";\"x\")");
    let (code, upd) = eng1.post(OPS, upd_body).await;
    assert!(code.is_success(), "{upd}");
    pump(&core).await;
    let upd = get(&mut eng1, &upd).await;
    assert_eq!(upd["status"], "done", "{upd}");
    assert_eq!(user("petrov").extra.get("title").map(String::as_str), Some("Кладовщик"));
    let (uri, b) = revert(&upd, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    assert_eq!(
        (r["operation"]["kind"].as_str(), &r["operation"]["params"]["attributes"]),
        (Some("user.update"), &json!({"title": ""}))
    );
    pump(&core).await;
    assert!(user("petrov").extra.get("title").is_none_or(|t| t.is_empty()), "атрибут очищен");

    // --- Флаги: срок действия → снова бессрочно ---
    let flags = run(
        &mut eng1,
        "user.set_flags",
        &petrov_p,
        json!({"flags": {"account_expires": {"at": "2030-01-01T00:00:00Z"}}}),
        key(),
    )
    .await;
    assert_eq!(flags["status"], "done", "{flags}");
    assert_ne!(user("petrov").account_expires, 0);
    let (uri, b) = revert(&flags, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!((code, r["operation"]["kind"].as_str()), (StatusCode::OK, Some("user.set_flags")), "{r}");
    pump(&core).await;
    let r = get(&mut eng1, &r["operation"]).await;
    assert_eq!((r["status"].as_str(), &r["after"]["account_expires"]), (Some("done"), &Value::Null), "{r}");

    // --- Необратимые: разблокировка и сброс пароля — без кнопки и с причиной ---
    dir.lock("petrov");
    let unlock = run(&mut eng1, "user.unlock", &petrov_p, json!({}), key()).await;
    assert_eq!((unlock["status"].as_str(), unlock["revertible"].as_bool()), (Some("done"), Some(false)), "{unlock}");
    let (uri, b) = revert(&unlock, key());
    let (code, e) = eng1.post(&uri, b).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("not_revertible")), "{e}");
    assert!(e["message"].as_str().unwrap().contains("Разблокировку не отменить"), "{e}");
    let reset = run(&mut eng1, "user.reset_password", &petrov_p, json!({}), key()).await;
    assert_eq!((reset["status"].as_str(), reset["revertible"].as_bool()), (Some("done"), Some(false)), "{reset}");
    let (uri, b) = revert(&reset, key());
    let (code, e) = eng1.post(&uri, b).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("not_revertible")), "{e}");

    // --- Отключение; объект изменили вне Pult — различия, откат только с подтверждением ---
    let off = run(&mut eng1, "user.disable", &sidorov_p, json!({}), key()).await;
    assert_eq!(off["status"], "done", "{off}");
    dir.enable("sidorov");
    let k = key();
    let (uri, b) = revert(&off, k.clone());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!((code, &r["operation"]), (StatusCode::OK, &Value::Null), "без подтверждения — только различия: {r}");
    assert_eq!(r["drift"], json!([{"field": "Учётка", "expected": "отключена", "actual": "включена"}]), "{r}");
    // Подтверждение — только показанных различий: с хешем других — снова различия.
    let shown = r["drift_hash"].as_str().unwrap().to_string();
    let confirm = |hash: &str| json!({"idempotency_key": k, "confirm": hash});
    let (code, stale) = eng1.post(&uri, confirm("0123456789")).await;
    assert_eq!((code, &stale["operation"], &stale["drift"]), (StatusCode::OK, &Value::Null, &r["drift"]), "{stale}");
    let (code, r) = eng1.post(&uri, confirm(&shown)).await;
    assert_eq!((code, r["operation"]["kind"].as_str()), (StatusCode::OK, Some("user.enable")), "{r}");
    assert_eq!(audit("directory.operation.revert_requested").await["confirmed"], json!(true));
    pump(&core).await;
    let en = get(&mut eng1, &r["operation"]).await;
    assert_eq!((en["status"].as_str(), en["changed"].as_bool()), (Some("done"), Some(false)), "уже было так: {en}");

    // --- Перенос → обратно ---
    let mv = run(&mut eng1, "user.move", &kozlov_p, json!({"to_ou": new_ou}), key()).await;
    assert_eq!(mv["status"], "done", "{mv}");
    // Обрыв между переносом в AD и записью итога: повтор видит учётку на месте, но перенос — его, и он обратим.
    sqlx::query(
        "UPDATE directory_operations SET status = 'running', started_at = now() - interval '1 hour', finished_at = NULL,
                changed = NULL, before = NULL, after = NULL WHERE id = $1::uuid",
    )
    .bind(id(&mv))
    .execute(&pool)
    .await
    .unwrap();
    pult_helpdesk::access::run_operation(&core, id(&mv).parse().unwrap(), false).await.unwrap();
    let mv = get(&mut eng1, &mv).await;
    assert_eq!(
        (mv["status"].as_str(), mv["changed"].as_bool(), mv["revertible"].as_bool()),
        (Some("done"), Some(true), Some(true)),
        "{mv}"
    );
    let (uri, b) = revert(&mv, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!((code, r["operation"]["kind"].as_str()), (StatusCode::OK, Some("user.move")), "{r}");
    pump(&core).await;
    assert_eq!(dir.user_dn("kozlov"), Some(format!("CN=Козлов Козьма,{users_ou}")));

    // --- Права и область: без права на обратный вид — 403, не видит операцию — 404, вне области — 403 ---
    let grant =
        run(&mut eng1, "group.add_member", &sidorov_p, json!({"group_dn": buh, "ticket_number": ticket}), key()).await;
    assert_eq!((grant["status"].as_str(), grant["ticket_number"].as_i64()), (Some("done"), Some(ticket)), "{grant}");
    let (uri, b) = revert(&grant, key());
    let (code, e) = eng3.post(&uri, b).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "без directory.group.remove_member: {e}");
    let (uri, b) = revert(&grant, key());
    let (code, e) = rep.post(&uri, b).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "не видит операцию: {e}");
    let (code, cfg) = admin.put("/api/admin/directory", settings(json!([new_ou]))).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    let (uri, b) = revert(&grant, key());
    let (code, e) = eng1.post(&uri, b).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "учётка вне области: {e}");
    let (code, cfg) = admin.put("/api/admin/directory", settings(full_scope.clone())).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    let (uri, b) = revert(&grant, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!(
        (code, r["operation"]["ticket_number"].as_i64()),
        (StatusCode::OK, Some(ticket)),
        "заявка — исходной операции: {r}"
    );
    pump(&core).await;
    assert!(!member("Бухгалтерия", "sidorov"));

    // --- Увольнение частичное (архивной OU нет в AD): вернуть только сделанное ---
    let decide = |b: &mut Browser, op: &Value, approve: bool| {
        let mut b = Browser { app: b.app.clone(), cookies: b.cookies.clone() };
        let uri = format!("{OPS}/{}/decision", id(op));
        async move {
            let (code, d) = b.post(&uri, json!({"approve": approve, "comment": "Решение"})).await;
            assert_eq!(code, StatusCode::OK, "{d}");
            d
        }
    };
    let (code, part) = eng1.post(OPS, body("user.offboard", &fedorov_p, json!({}), key())).await;
    assert!(code.is_success(), "{part}");
    decide(&mut eng2, &part, true).await;
    pump(&core).await;
    let part = get(&mut eng1, &part).await;
    assert_eq!((part["status"].as_str(), part["revertible"].as_bool()), (Some("failed"), Some(true)), "{part}");
    assert!(user("fedorov").uac & 2 != 0 && !member("Склад", "fedorov"), "отключена и убрана из групп");
    let (uri, b) = revert(&part, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    let re = r["operation"].clone();
    assert_eq!(
        (re["kind"].as_str(), re["status"].as_str()),
        (Some("user.reinstate"), Some("queued")),
        "без согласования: {r}"
    );
    assert_eq!(re["params"]["reinstate"]["to_ou"], Value::Null, "перенос не состоялся — не переносить: {re}");
    pump(&core).await;
    let re = get(&mut eng1, &re).await;
    assert_eq!(re["status"], "done", "{re}");
    assert_eq!(user("fedorov").uac & 2, 0, "включена");
    assert!(member("Склад", "fedorov") && member("Бухгалтерия", "fedorov"), "группы возвращены");
    assert_eq!(dir.user_dn("fedorov"), Some(format!("CN=Фёдоров Фёдор,{users_ou}")));

    // «Повторить» откаченное увольнение нельзя: прежнее согласование уволило бы возвращённого сотрудника.
    let (code, e) = eng1.post(&format!("{OPS}/{}/retry", id(&part)), json!({})).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("already_reverted")), "{e}");

    // --- Увольнение полное → возврат: включить, группы, описание, из архива обратно ---
    dir.add_ou(&fired);
    let (code, off) = eng1.post(OPS, body("user.offboard", &ivanov_p, json!({}), key())).await;
    assert!(code.is_success(), "{off}");
    decide(&mut eng2, &off, true).await;
    pump(&core).await;
    let off = get(&mut eng1, &off).await;
    assert_eq!(off["status"], "done", "{off}");
    assert_eq!(dir.user_dn("ivanov"), Some(format!("CN=Иванов Иван,{fired}")));
    let (uri, b) = revert(&off, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    pump(&core).await;
    let re = get(&mut eng1, &r["operation"]).await;
    assert_eq!((re["kind"].as_str(), re["status"].as_str()), (Some("user.reinstate"), Some("done")), "{re}");
    assert_eq!(dir.user_dn("ivanov"), Some(format!("CN=Иванов Иван,{users_ou}")));
    assert_eq!(user("ivanov").uac & 2, 0, "включена");
    assert!(member("Склад", "ivanov") && member("Бухгалтерия", "ivanov"), "группы возвращены");
    assert!(user("ivanov").extra.get("description").is_none_or(|d| d.is_empty()), "описание «до» — пустое");
    let a = audit("directory.user.reinstate").await;
    assert!(a.is_object(), "аудит возврата");
    // Откат возврата — новое увольнение: через согласование; отклоняем.
    let (uri, b) = revert(&re, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!(
        (code, r["operation"]["kind"].as_str(), r["operation"]["approval"].as_str()),
        (StatusCode::OK, Some("user.offboard"), Some("pending")),
        "{r}"
    );
    decide(&mut eng2, &r["operation"], false).await;

    // --- Создание учётки → откат отключением (учётка уже в справочнике: точечная синхронизация после создания) ---
    let (code, cr) = eng1
        .post(
            "/api/directory/users",
            json!({"user": {"last_name": "Новиков", "first_name": "Ной", "middle_name": "", "ou": new_ou,
                            "groups": [], "attributes": {}},
                   "basis": "Приём на работу", "idempotency_key": key(), "confirm": true}),
        )
        .await;
    assert!(code.is_success(), "{cr}");
    pump(&core).await;
    let cr = get(&mut eng1, &cr).await;
    assert_eq!(cr["status"], "done", "{cr}");
    let login = cr["login"].as_str().unwrap().to_string();
    let (uri, b) = revert(&cr, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!((code, r["operation"]["kind"].as_str()), (StatusCode::OK, Some("user.disable")), "{r}");
    pump(&core).await;
    let created = dir.snapshot().into_iter().find(|u| u.sam == login).unwrap();
    assert_ne!(created.uac & 2, 0, "созданная учётка отключена");

    // --- Группа: изменение → вернуть описание; создание → удаление через согласование; удаление необратимо ---
    let (code, gu) = eng2
        .post(
            "/api/directory/groups/update",
            json!({"dn": sklad, "description": "Склад №1", "basis": "Уточнили", "idempotency_key": key(), "confirm": true}),
        )
        .await;
    assert!(code.is_success(), "{gu}");
    pump(&core).await;
    assert_eq!(dir.group("Склад").unwrap().description.as_deref(), Some("Склад №1"));
    let gu = get(&mut eng2, &gu).await;
    let (uri, b) = revert(&gu, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!((code, r["operation"]["kind"].as_str()), (StatusCode::OK, Some("group.update")), "{r}");
    pump(&core).await;
    assert!(dir.group("Склад").unwrap().description.is_none_or(|d| d.is_empty()), "описание вернулось");

    let (code, gc) = eng1
        .post(
            "/api/directory/groups",
            json!({"group": {"ou": group_ou, "name": "Касса", "sam": "Kassa", "category": "security",
                             "scope": "global", "description": "Кассиры"},
                   "basis": "Новая группа", "idempotency_key": key(), "confirm": true}),
        )
        .await;
    assert!(code.is_success(), "{gc}");
    pump(&core).await;
    let gc = get(&mut eng1, &gc).await;
    assert_eq!(gc["status"], "done", "{gc}");
    let (uri, b) = revert(&gc, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!(
        (code, r["operation"]["kind"].as_str(), r["operation"]["status"].as_str()),
        (StatusCode::OK, Some("group.delete"), Some("approval")),
        "{r}"
    );
    let del = r["operation"].clone();
    decide(&mut eng2, &del, true).await;
    pump(&core).await;
    assert!(dir.group("Касса").is_none(), "созданная группа удалена");
    let del = get(&mut eng1, &del).await;
    assert_eq!((del["status"].as_str(), del["revertible"].as_bool()), (Some("done"), Some(false)), "{del}");
    let (uri, b) = revert(&del, key());
    let (code, e) = eng1.post(&uri, b).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("not_revertible")), "{e}");

    // Ждёт согласования: увольнение Козлова.
    let (code, pending) = eng1.post(OPS, body("user.offboard", &kozlov_p, json!({}), key())).await;
    assert!(code.is_success(), "{pending}");

    // --- Отчёт «Изменения AD»: права, итоги, фильтры, страницы ---
    const REPORT: &str = "/api/directory/report";
    let (code, _) = eng3.get(REPORT).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "без directory.report");
    let (code, _) = eng1.get(REPORT).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "права на операции не дают отчёта");
    let (code, all) = rep.get(&format!("{REPORT}?limit=500")).await;
    assert_eq!(code, StatusCode::OK, "{all}");
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM directory_operations").fetch_one(&pool).await.unwrap();
    let s = &all["summary"];
    assert_eq!((s["total"].as_i64(), all["total"].as_i64()), (Some(total), Some(total)), "{s}");
    let sum: i64 =
        ["done", "unchanged", "failed", "approval", "rejected", "pending"].iter().map(|k| s[k].as_i64().unwrap()).sum();
    assert_eq!(sum, total, "{s}");
    assert_eq!(
        (s["failed"].as_i64(), s["rejected"].as_i64(), s["approval"].as_i64(), s["unchanged"].as_i64()),
        (Some(1), Some(1), Some(1), Some(1)),
        "не удалось — частичное увольнение, отклонено — откат возврата, ждёт — увольнение Козлова, уже было так — включение: {s}"
    );
    let rows = all["rows"].as_array().unwrap();
    // Ошибка — как в журнале операций (без диагностики AD).
    let failed = rows.iter().find(|r| r["outcome"] == "failed").unwrap();
    assert_eq!(failed["error"], part["error"], "{failed}");
    assert!(rows.iter().any(|r| r["reverts_number"].as_i64() == Some(number)), "откат виден как «откат операции №»");
    let (_, admin_view) = admin.get(REPORT).await;
    assert_eq!(admin_view["total"].as_i64(), Some(total), "суперадминистратор — тоже");
    let session = Browser { app: rep.app.clone(), cookies: rep.cookies.clone() };
    let count = |q: String| {
        let mut b = Browser { app: session.app.clone(), cookies: session.cookies.clone() };
        async move {
            let (code, r) = b.get(&format!("{REPORT}?limit=500&{q}")).await;
            assert_eq!(code, StatusCode::OK, "{q}: {r}");
            r
        }
    };
    let r = count("kind=user.reinstate".into()).await;
    assert_eq!(r["total"].as_i64(), Some(2), "{r}");
    let r = count(format!("requester={u2}")).await;
    assert_eq!(r["total"].as_i64(), Some(1), "eng2 запросил только изменение группы: {r}");
    assert_eq!(r["rows"][0]["kind"], "group.update");
    assert!(r["requesters"].as_array().unwrap().iter().any(|x| x["id"] == json!(u1)), "{r}");
    assert_eq!(count("requester=robot".into()).await["total"].as_i64(), Some(0));
    let r = count(format!("ticket={ticket}")).await;
    assert_eq!(r["total"].as_i64(), Some(2), "операция и её откат — с заявкой: {r}");
    let r = count(format!("ou={}", enc(&fired))).await;
    let kinds: Vec<&str> = r["rows"].as_array().unwrap().iter().map(|x| x["kind"].as_str().unwrap()).collect();
    assert!(kinds.len() >= 2 && kinds.iter().all(|k| *k == "user.offboard" || *k == "user.reinstate"), "{kinds:?}");
    let spaced = fired.to_lowercase().replace(',', ", ");
    assert_eq!(count(format!("ou={}", enc(&spaced))).await["total"], r["total"], "OU сравнивается как DN");
    let (code, page) = rep.get(&format!("{REPORT}?limit=2&offset=1")).await;
    assert_eq!(
        (code, page["rows"].as_array().unwrap().len(), page["total"].as_i64()),
        (StatusCode::OK, 2, Some(total)),
        "{page}"
    );
    for bad in
        ["from=2026-02-01&to=2026-01-01", "from=2020-01-01&to=2026-01-01", "kind=user.delete", "ou=abc", "requester=x"]
    {
        let (code, e) = rep.get(&format!("{REPORT}?{bad}")).await;
        assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_report")), "{bad}: {e}");
    }

    // --- Выгрузка CSV: формулы обезврежены, «;» и кавычки экранированы, выгрузка в аудите ---
    let (code, _, _) = eng3.raw(Method::GET, &format!("{REPORT}.csv"), None).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, ctype, csv) = rep.raw(Method::GET, &format!("{REPORT}.csv"), None).await;
    assert_eq!(code, StatusCode::OK, "{csv}");
    assert!(ctype.starts_with("text/csv"), "{ctype}");
    assert!(csv.starts_with("\u{feff}№;Создана;Завершена;Операция;Итог;"), "{csv}");
    assert!(csv.contains("\"'=HYPERLINK(\"\"http://example.com\"\";\"\"x\"\")\""), "формула обезврежена: {csv}");
    assert!(!csv.contains(";=HYPERLINK"), "{csv}");
    assert_eq!(csv.matches("\r\n").count() as i64, total + 1, "строки — по одной на операцию");
    assert_eq!(audit("directory.report.export").await["rows"].as_i64(), Some(total));
    // Предел выгрузки: больше 10 000 строк — сузить фильтр.
    sqlx::query(
        "INSERT INTO directory_operations (idempotency_key, kind, account_id, target_dn, basis, status, robot)
         SELECT 'robot:bulk-' || g, 'user.unlock', a.id, a.dn, 'Массово', 'done', true
           FROM generate_series(1, 10001) g, ad_accounts a WHERE a.sam_account_name = 'petrov'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (code, e) = rep.get(&format!("{REPORT}.csv")).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_report")), "{e}");
    let (code, _, _) = rep.raw(Method::GET, &format!("{REPORT}.csv?kind=user.reinstate"), None).await;
    assert_eq!(code, StatusCode::OK, "по фильтру — в пределах");

    // --- Фильтр по OU — до предела выгрузки; OU с кириллицей и экранированной запятой ---
    let tricky = format!(r"OU=Склад\, Север,{BASE_DN}");
    let old = |key: &'static str, dn: String, at: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO directory_operations (idempotency_key, kind, account_id, target_dn, basis, status, robot, created_at)
                 SELECT $1, 'user.unlock', a.id, $2, 'Старая', 'done', true, coalesce($3::text::timestamptz, now() - interval '2 hours')
                   FROM ad_accounts a WHERE a.sam_account_name = 'petrov'",
            )
            .bind(format!("robot:old-{key}"))
            .bind(dn)
            .bind(Some(at).filter(|a| !a.is_empty()))
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    old("a", format!("CN=Петров Пётр,{tricky}"), "").await;
    old("b", format!("CN=Петров Пётр,OU=Ночная смена,{tricky}"), "").await;
    old("c", format!("CN=Петров Пётр,OU=Север,{BASE_DN}"), "").await;
    old("d", format!(r"CN=Петров Пётр,OU=Юг\,OU=Склад\, Север,{BASE_DN}"), "").await;
    let q = format!("ou={}", enc(&tricky.to_lowercase().replace(",dc=", ", dc=")));
    let r = count(q.clone()).await;
    assert_eq!((r["total"].as_i64(), r["summary"]["done"].as_i64()), (Some(2), Some(2)), "только внутри OU: {r}");
    let (code, _, csv) = rep.raw(Method::GET, &format!("{REPORT}.csv?{q}"), None).await;
    assert_eq!((code, csv.matches("\r\n").count()), (StatusCode::OK, 3), "выгрузка полная: {csv}");

    // --- Границы периода — по часовому поясу Helpdesk; неизвестный пояс — UTC ---
    for (k, at) in [
        ("e", "2025-03-09T13:59:59Z"),
        ("f", "2025-03-09T14:00:00Z"),
        ("g", "2025-03-10T13:59:59Z"),
        ("h", "2025-03-10T14:00:00Z"),
    ] {
        old(k, format!("CN=Петров Пётр,{users_ou}"), at).await;
    }
    for (tz, day9, day10, day11) in [("Asia/Vladivostok", 1, 2, 1), ("Нет/Такого", 2, 2, 0)] {
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES ('helpdesk', jsonb_build_object('timezone', $1::text))
             ON CONFLICT (key) DO UPDATE SET value = settings.value || excluded.value",
        )
        .bind(tz)
        .execute(&pool)
        .await
        .unwrap();
        for (day, want) in [("2025-03-09", day9), ("2025-03-10", day10), ("2025-03-11", day11)] {
            let r = count(format!("from={day}&to={day}")).await;
            assert_eq!(r["total"].as_i64(), Some(want), "{tz} {day}: {r}");
        }
    }
    sqlx::query("UPDATE settings SET value = value || '{\"timezone\": \"Europe/Moscow\"}' WHERE key = 'helpdesk'")
        .execute(&pool)
        .await
        .unwrap();

    // --- Группу удалили и создали заново с тем же DN — откат её не трогает ---
    let refused = |r: &(StatusCode, Value), error: &str| {
        assert_eq!((r.0, r.1["error"].as_str()), (StatusCode::BAD_REQUEST, Some(error)), "{}", r.1);
        assert!(r.1.get("drift").is_none(), "без различий: {}", r.1);
    };
    let (code, gc) = eng1
        .post(
            "/api/directory/groups",
            json!({"group": {"ou": group_ou, "name": "Архив", "sam": "Arhiv", "category": "security",
                             "scope": "global", "description": "Архивариусы"},
                   "basis": "Новая группа", "idempotency_key": key(), "confirm": true}),
        )
        .await;
    assert!(code.is_success(), "{gc}");
    pump(&core).await;
    let arhiv = format!("CN=Архив,{group_ou}");
    let (code, gu) = eng1
        .post(
            "/api/directory/groups/update",
            json!({"dn": arhiv, "description": "Архив №2", "basis": "Уточнили", "idempotency_key": key(), "confirm": true}),
        )
        .await;
    assert!(code.is_success(), "{gu}");
    pump(&core).await;
    // Привилегированная группа с расхождением — отказ без атрибутов.
    dir.set_group(&arhiv, |g| (g.privileged, g.description) = (true, Some("Секрет".into())));
    let (uri, b) = revert(&gu, key());
    refused(&eng1.post(&uri, b).await, "protected_group");
    dir.remove_group("Архив");
    dir.add_group_in("Архив", &group_ou, &[]);
    for op in [&gc, &gu] {
        let (uri, b) = revert(op, key());
        refused(&eng1.post(&uri, b).await, "group_replaced");
    }
    assert!(dir.group("Архив").is_some());

    // --- Своя и служебная учётка — отказ до чтения AD, без различий ---
    let eng1_p = one(PERSON, "eng1").await.to_string();
    let title = run(&mut eng2, "user.update", &eng1_p, json!({"attributes": {"title": "Инженер"}}), key()).await;
    assert_eq!(title["status"], "done", "{title}");
    dir.set_user("eng1", |u| _ = u.extra.insert("title".into(), "Секрет".into()));
    let (uri, b) = revert(&title, key());
    let (code, e) = eng1.post(&uri, b.clone()).await;
    assert_eq!((code, e.get("drift")), (StatusCode::FORBIDDEN, None), "своя учётка: {e}");
    let bind: String = sqlx::query_scalar(
        "UPDATE ad_domains d SET bind_dn = a.dn FROM ad_accounts a, ad_domains o
          WHERE a.sam_account_name = 'eng1' AND o.id = d.id RETURNING o.bind_dn",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    refused(&eng2.post(&uri, b).await, "service_account");
    sqlx::query("UPDATE ad_domains SET bind_dn = $1").bind(&bind).execute(&pool).await.unwrap();

    // --- Операция изменилась, пока готовился откат; два отката сразу ---
    let add = run(&mut eng1, "group.add_member", &petrov_p, json!({"group_dn": buh}), key()).await;
    assert_eq!((add["status"].as_str(), add["changed"].as_bool()), (Some("done"), Some(true)), "{add}");
    let (uri, b) = revert(&add, key());
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("UPDATE directory_operations SET attempt = attempt + 1 WHERE id = $1::uuid")
        .bind(id(&add))
        .execute(&mut *tx)
        .await
        .unwrap();
    let ((code, e), ()) = tokio::join!(eng1.post(&uri, b), async {
        // Откат прочитал операцию и ждёт её блокировку.
        for _ in 0..200 {
            let waits: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waits > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tx.commit().await.unwrap();
    });
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("operation_changed")), "{e}");
    let ((uri, b1), (_, b2)) = (revert(&add, key()), revert(&add, key()));
    let (r1, r2) = tokio::join!(eng1.post(&uri, b1), eng2.post(&uri, b2));
    let (won, lost) = if r1.0 == StatusCode::OK { (r1, r2) } else { (r2, r1) };
    assert_eq!((won.0, won.1["operation"]["reverts"].clone()), (StatusCode::OK, add["id"].clone()), "{}", won.1);
    refused(&lost, "already_reverted");
    pump(&core).await;

    // --- Заявка исходной операции — только с правом работать с заявками ---
    run(&mut eng1, "group.add_member", &sidorov_p, json!({"group_dn": sklad}), key()).await;
    let out =
        run(&mut eng1, "group.remove_member", &sidorov_p, json!({"group_dn": sklad, "ticket_number": ticket}), key())
            .await;
    assert_eq!((out["status"].as_str(), out["ticket_number"].as_i64()), (Some("done"), Some(ticket)), "{out}");
    let (uri, b) = revert(&out, key());
    let (code, r) = eng3.post(&uri, b).await;
    assert_eq!((code, &r["operation"]["ticket_number"]), (StatusCode::OK, &Value::Null), "{r}");
    pump(&core).await;

    // --- Увольнение закончено повтором, который сам ничего не менял, — обратимо; группы «Запроса доступа» остаются ---
    let orlov_p = one(PERSON, "orlov").await.to_string();
    let (code, off) = eng1.post(OPS, body("user.offboard", &orlov_p, json!({}), key())).await;
    assert!(code.is_success(), "{off}");
    decide(&mut eng2, &off, true).await;
    pump(&core).await;
    sqlx::query("UPDATE directory_operations SET changed = false WHERE id = $1::uuid")
        .bind(id(&off))
        .execute(&pool)
        .await
        .unwrap();
    let off = get(&mut eng1, &off).await;
    assert_eq!((off["status"].as_str(), off["revertible"].as_bool()), (Some("done"), Some(true)), "{off}");
    let outcome = |r: &Value, op: &Value| {
        r["rows"].as_array().unwrap().iter().find(|x| x["id"] == op["id"]).unwrap()["outcome"].clone()
    };
    assert_eq!(outcome(&count("kind=user.offboard".into()).await, &off), "done", "не «уже было так»");
    sqlx::query(
        "INSERT INTO access_resources (kind, name, group_dn, owner_id) VALUES ('ad_group', 'Склад', $1, $2::uuid)",
    )
    .bind(sklad.to_lowercase().replace(",ou=", ", ou="))
    .bind(&ivanov_p)
    .execute(&pool)
    .await
    .unwrap();
    let (uri, b) = revert(&off, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!((code, r["operation"]["kind"].as_str()), (StatusCode::OK, Some("user.reinstate")), "{r}");
    let note = r["notes"].as_array().unwrap().iter().any(|n| {
        let n = n.as_str().unwrap();
        n.contains("запросите доступ заново") && n.contains("CN=Склад") && !n.contains("Бухгалтерия")
    });
    assert!(note, "{r}");
    // Контроллеры недоступны до последней попытки: повтора у возврата нет — запросить «Вернуть» ещё раз.
    let dcs = |v: Vec<String>| sqlx::query("UPDATE ad_domains SET controllers = $1").bind(v).execute(&pool);
    dcs(vec!["127.0.0.1:1".into()]).await.unwrap();
    let op: Uuid = id(&r["operation"]).parse().unwrap();
    pult_helpdesk::access::run_operation(&core, op, true).await.unwrap();
    dcs(vec![dc.endpoint()]).await.unwrap();
    let lost = get(&mut eng1, &r["operation"]).await;
    let error = lost["error"].as_str().unwrap();
    assert!(error.contains("запросите «Вернуть» у увольнения ещё раз") && !error.contains("Повторить"), "{error}");
    // Уволенный остался администратором домена (основной группой): возврат не включает его и ничего не меняет.
    dir.add_privileged_group("Domain Admins", 512);
    dir.set_primary_group("orlov", "Domain Admins");
    let (uri, b) = revert(&off, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!(code, StatusCode::OK, "{r}");
    pump(&core).await;
    let re = get(&mut eng1, &r["operation"]).await;
    assert_eq!(re["status"], "failed", "{re}");
    assert!(re["error"].as_str().unwrap().contains("привилегированная"), "{re}");
    assert!(user("orlov").uac & 2 != 0 && user("orlov").dn().ends_with(&fired), "отключён и в архиве");
    dir.set_user("orlov", |u| u.primary_group = 513);
    dir.remove_group("Domain Admins");
    let (uri, b) = revert(&off, key());
    let (code, r) = eng1.post(&uri, b).await;
    assert_eq!(code, StatusCode::OK, "после сбоя — ещё раз: {r}");
    pump(&core).await;
    let re = get(&mut eng1, &r["operation"]).await;
    assert_eq!(re["status"], "done", "{re}");
    assert!(member("Бухгалтерия", "orlov") && !member("Склад", "orlov"), "группа ресурса не возвращена");
    assert_eq!(dir.user_dn("orlov"), Some(format!("CN=Орлов Олег,{users_ou}")));
    let done = &audit("directory.user.reinstate").await["params"]["reinstate"]["done"];
    assert_eq!((&done["skipped"], &done["access"]), (&json!([sklad]), &json!([sklad])), "{done}");
    // Выполнение возврата оборвалось перед записью итога: повтор доводит до конца и остаётся обратимым.
    sqlx::query(
        "UPDATE directory_operations SET status = 'running', started_at = now() - interval '1 day', finished_at = NULL,
                changed = NULL, after = NULL WHERE id = $1::uuid",
    )
    .bind(id(&re))
    .execute(&pool)
    .await
    .unwrap();
    pult_helpdesk::access::run_operation(&core, id(&re).parse().unwrap(), false).await.unwrap();
    let re = get(&mut eng1, &re).await;
    assert_eq!(
        (re["status"].as_str(), re["changed"].as_bool(), re["revertible"].as_bool()),
        (Some("done"), Some(false), Some(true)),
        "{re}"
    );
    assert_eq!(outcome(&count("kind=user.reinstate".into()).await, &re), "done");

    // --- «Повторить» против отката: побеждает один ---
    let zaytsev_p = one(PERSON, "zaytsev").await.to_string();
    let (code, off) = eng1.post(OPS, body("user.offboard", &zaytsev_p, json!({}), key())).await;
    assert!(code.is_success(), "{off}");
    decide(&mut eng2, &off, true).await;
    pump(&core).await;
    sqlx::query("UPDATE directory_operations SET status = 'failed', verified = false, error = 'x' WHERE id = $1::uuid")
        .bind(id(&off))
        .execute(&pool)
        .await
        .unwrap();
    let (uri, b) = revert(&off, key());
    let retry = format!("{OPS}/{}/retry", id(&off));
    let (back, again) = tokio::join!(eng1.post(&uri, b), eng2.post(&retry, json!({})));
    assert_ne!(back.0.is_success(), again.0.is_success(), "откат: {}; повтор: {}", back.1, again.1);
    pump(&core).await;
    assert_eq!(user("zaytsev").uac & 2 != 0, again.0.is_success(), "итог — победившего");
}
