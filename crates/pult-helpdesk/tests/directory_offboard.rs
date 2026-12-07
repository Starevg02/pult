//! Перенос и увольнение в AD (ADR-0007, этап 4) на настоящей PostgreSQL и поддельном DC.
//! Нужен `PULT_TEST_DATABASE_URL` (в CI задан). Тест создаёт отдельную базу.
//!
//! Сценарий: архивная OU — встроенный контейнер и пересечение с OU создания или области записи — отказ; без неё
//! увольнение недоступно. Без права на перенос и увольнение — 403 до обращения к AD, одинаковый для любых
//! учёток. Перенос: в OU создания — по objectGUID, справочник с новым DN, аудит «было/стало»; повтор после
//! переноса не переносит второй раз; живая аренда выполнения не перехватывается, просроченная — забирается одним;
//! вне области, в архивную OU и в ту же OU — отказ; занятое имя (CN) в целевой OU — понятная ошибка без
//! суффиксов; номер заявки — только с правом работать с заявками. Увольнение из пункта чек-листа шаблона
//! «Увольнение сотрудника»: без согласования не выполняется, своё не согласовать; ошибка на середине (архивной OU
//! нет в AD) — состояние в тексте; привилегированная группа внутри области не останавливает увольнение (в отчёте
//! «уберите вручную»); устаревшее согласование и второй запрос — отказ «Повторить»; «Повторить» сверяет факт:
//! учётку снова включили и добавили в группу области — отключает и убирает, сделанное второй раз не пишет; итог —
//! отключена, убрана из групп области (группы вне области остаются и видны в отчёте), описание «Уволен
//! ДД.ММ.ГГГГ, заявка #N», в архивной OU; аудит «было» — включена; сотрудник в архиве, вход в Pult закрыт; доступы
//! забраны (через группу — сразу, ручной — роботу), отчёт о выданном — в заявке (полный) и руководителю (DN
//! руководителя сравнивается как DN; без номеров заявок и групп вне области); пункт чек-листа выполнен. Учётка в
//! архиве: только чтение; возврат переносом — отдельным правом. Привилегированная учётка — отказ. Шаг сценария
//! `ad.offboard`: роли «Робот» права не выдано по умолчанию, с правом — через согласование вторым человеком;
//! «Продолжить» согласовавшим не делает его исполнителем.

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
    let name = format!("pult_offboard_{}", std::process::id());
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
fn offboard_acceptance() {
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
    let mgr = FakeUser::person("mgr", "Начальников", "Пётр", 20);
    let mut ivanov = FakeUser::person("ivanov", "Иванов", "Иван", 10);
    // DN руководителя записан с пробелами после запятых: сравнение как DN, а не как строки.
    ivanov.extra.insert("manager".into(), mgr.dn().replace(',', ", "));
    // Тёзка в OU создания: перенос Козлова туда упрётся в занятое имя.
    let mut kozlov2 = FakeUser::person("kozlov2", "Козлов", "Козьма", 14);
    kozlov2.dn_override = Some(format!("CN=Козлов Козьма,{new_ou}"));
    let dir = Directory::new(vec![
        FakeUser::person("admin", "Админов", "Адам", 1),
        FakeUser::person("eng1", "Инженеров", "Первый", 2),
        FakeUser::person("eng2", "Согласов", "Второй", 3),
        mgr,
        ivanov,
        FakeUser::person("petrov", "Петров", "Пётр", 11),
        FakeUser::person("sidorov", "Сидоров", "Сидор", 12),
        FakeUser::person("kozlov", "Козлов", "Козьма", 13),
        kozlov2,
        FakeUser::person("boss", "Боссов", "Босс", 15).protected(),
        // Кадровик: право увольнять, но не работать с заявками.
        FakeUser::person("hr", "Кадров", "Кирилл", 16),
    ]);
    dir.add_ou(&new_ou);
    dir.add_ou(&group_ou);
    let sklad = dir.add_group_in("Склад", &group_ou, &["ivanov", "sidorov"]);
    dir.add_group_in("Бухгалтерия", &group_ou, &["ivanov"]);
    let prn = dir.add_group_in("PRN-2", &group_ou, &["ivanov"]);
    // Группа вне области записи: Pult её не трогает, в отчёте она видна.
    dir.add_group("Чужая", &["ivanov"]);
    // Группа внутри области, но вложенная в Domain Admins: Pult её состав не меняет — «уберите вручную».
    dir.add_privileged_group("Domain Admins", 512);
    dir.add_group_in("Админы склада", &group_ou, &["ivanov"]);
    dir.nest_group("Domain Admins", "Админы склада");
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
            files_dir: std::env::temp_dir().join(format!("pult-offboard-{}", std::process::id())),
        },
    };
    let (router, _) = utoipa_axum::router::OpenApiRouter::new()
        .merge(<CoreModule as Module<St>>::routes(&CoreModule))
        .merge(<PeopleModule as Module<St>>::routes(&PeopleModule))
        .merge(<HelpdeskModule as Module<St>>::routes(&HelpdeskModule))
        .merge(<DirectoryModule as Module<St>>::routes(&DirectoryModule))
        .split_for_parts();
    let app: Router = router.with_state(st.clone());
    let moves = || dc.stats.moves.load(Ordering::Relaxed);
    let modifies = || dc.stats.modifies.load(Ordering::Relaxed);
    let requests = || dc.stats.requests.load(Ordering::Relaxed);

    let mut admin = Browser::login(&app, "admin").await;
    let (code, s) = admin.post("/api/admin/ad/sync", json!({"kind": "full"})).await;
    assert_eq!(code, StatusCode::OK, "{s}");
    let mut eng1 = Browser::login(&app, "eng1").await;
    let mut eng2 = Browser::login(&app, "eng2").await;
    let _ = Browser::login(&app, "ivanov").await;
    let mut mgr_b = Browser::login(&app, "mgr").await;
    let mut hr = Browser::login(&app, "hr").await;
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
    let (ivanov_user, mgr_user) = (one(USER, "ivanov").await, one(USER, "mgr").await);
    let ivanov_p = one(PERSON, "ivanov").await.to_string();
    let petrov_p = one(PERSON, "petrov").await.to_string();
    let kozlov_p = one(PERSON, "kozlov").await.to_string();
    let boss_p = one(PERSON, "boss").await.to_string();
    let sidorov_p = one(PERSON, "sidorov").await.to_string();
    let eng1_p = one(PERSON, "eng1").await.to_string();
    let mgr_p = one(PERSON, "mgr").await;

    // Роли «Робот» перенос и увольнение по умолчанию не выданы.
    let robot_has: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM role_permissions rp JOIN roles r ON r.id = rp.role_id
                         WHERE r.code = 'robot' AND rp.permission IN ('directory.user.move', 'directory.user.offboard'))",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!robot_has, "роли «Робот» перенос и увольнение не выдаются по умолчанию");
    sqlx::query("INSERT INTO roles (code, name) VALUES ('offboard', 'Увольнения')").execute(&pool).await.unwrap();
    let (code, b) = admin
        .put(
            "/api/admin/roles/offboard/permissions",
            json!({"permissions": ["directory.user.offboard", "directory.user.move", "directory.user.enable",
                                   "directory.account.view"]}),
        )
        .await;
    assert!(code.is_success(), "{b}");
    for u in [u1, u2] {
        let (code, b) =
            admin.put(&format!("/api/admin/users/{u}/roles"), json!({"roles": ["engineer", "offboard"]})).await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    }
    let hr_user = one(USER, "hr").await;
    let (code, b) = admin.put(&format!("/api/admin/users/{hr_user}/roles"), json!({"roles": ["offboard"]})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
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
    let account_dn = |login: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT dn FROM ad_accounts WHERE sam_account_name = $1")
                .bind(login)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let mut n = 0;
    let mut key = move || {
        n += 1;
        format!("offboard-test-{n}")
    };
    let body = |kind: &str, person: &str, extra: Value, key: String| {
        let mut b = json!({"kind": kind, "person_id": person, "basis": "Кадровое решение", "idempotency_key": key,
                           "confirm": true});
        if let (Some(o), Value::Object(e)) = (b.as_object_mut(), extra) {
            o.extend(e);
        }
        b
    };
    const OPS: &str = "/api/directory/operations";

    // --- Архивная OU: встроенный контейнер и пересечение с OU создания — отказ; без неё увольнения нет ---
    let settings = |archive: &str| {
        json!({"writer_bind_dn": WRITER_DN, "writer_password": WRITER_PASS, "user_ous": [users_ou], "groups": [],
               "group_ous": [group_ou], "create_ous": [new_ou], "archive_ou": archive})
    };
    for bad in [
        format!("CN=Users,{BASE_DN}"),
        new_ou.clone(),
        format!("OU=Sub,{new_ou}"),
        users_ou.clone(),
        format!("OU=Sub,{users_ou}"),
        BASE_DN.to_string(),
        "Архив".to_string(),
    ] {
        let (code, e) = admin.put("/api/admin/directory", settings(&bad)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}: {e}");
    }
    let (code, cfg) = admin.put("/api/admin/directory", settings("")).await;
    assert_eq!(code, StatusCode::OK, "{cfg}");
    let (code, e) = eng1.post(OPS, body("user.offboard", &ivanov_p, json!({}), key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("archive_not_configured")), "{e}");
    // Архивной OU пока нет в AD: увольнение остановится на переносе.
    let (code, cfg) = admin.put("/api/admin/directory", settings(&fired)).await;
    assert_eq!((code, cfg["archive_ou"].as_str()), (StatusCode::OK, Some(fired.as_str())), "{cfg}");
    assert_eq!(audit("directory.settings.update").await["after"]["archive_ou"], json!(fired));

    // --- Без права на перенос и увольнение — 403 до обращения к AD, одинаковый для любых учёток ---
    let seen = requests();
    let nobody = Uuid::max().to_string();
    let mgr_own = mgr_p.to_string();
    for person in [&ivanov_p, &boss_p, &mgr_own, &nobody] {
        for (kind, extra) in [("user.offboard", json!({})), ("user.move", json!({"to_ou": new_ou}))] {
            let (code, e) = mgr_b.post(OPS, body(kind, person, extra, key())).await;
            assert_eq!(code, StatusCode::FORBIDDEN, "{kind} {person}: {e}");
            assert_eq!(e["error"], json!("forbidden"), "{e}");
        }
    }
    assert_eq!(requests(), seen, "к AD не обращались");
    // Архивная OU — не цель переноса: в списке целей её нет, запрос — запрет.
    let (code, acc) = eng1.get(&format!("/api/directory/persons/{kozlov_p}/account")).await;
    assert_eq!(code, StatusCode::OK, "{acc}");
    let targets = acc["move_targets"].as_array().unwrap();
    assert!(targets.contains(&json!(new_ou)) && !targets.contains(&json!(fired)), "{acc}");
    let (code, e) = eng1.post(OPS, body("user.move", &kozlov_p, json!({"to_ou": fired}), key())).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "в архив переносит только увольнение: {e}");

    // --- Перенос: в OU создания, по objectGUID; справочник — с новым DN; аудит «было/стало» ---
    let (code, mv) = eng1.post(OPS, body("user.move", &petrov_p, json!({"to_ou": new_ou}), key())).await;
    assert_eq!((code, mv["status"].as_str()), (StatusCode::ACCEPTED, Some("queued")), "{mv}");
    pump(&core).await;
    let (_, v) = eng1.get(&format!("{OPS}/{}", id(&mv))).await;
    assert_eq!((v["status"].as_str(), v["changed"].as_bool()), (Some("done"), Some(true)), "{v}");
    let petrov_new = format!("CN=Петров Пётр,{new_ou}");
    assert_eq!(dir.user_dn("petrov"), Some(petrov_new.clone()));
    assert_eq!(moves(), 1);
    assert_eq!(account_dn("petrov").await, petrov_new, "справочник — с новым DN");
    let a = audit("directory.user.move").await;
    assert_eq!(a["before"]["dn"], json!(format!("CN=Петров Пётр,{users_ou}")), "{a}");
    assert_eq!(a["after"]["dn"], json!(petrov_new), "{a}");
    // Повтор после переноса (задача пережила запись в AD): учётка по objectGUID уже на месте — второго нет.
    // Прежнее место операция не запомнила — «уже было так».
    sqlx::query(
        "UPDATE directory_operations SET status = 'queued', finished_at = NULL, params = params #- '{move_to,started_from}'
          WHERE id = $1::uuid",
    )
        .bind(id(&mv))
        .execute(&pool)
        .await
        .unwrap();
    let again = pult_helpdesk::access::run_operation(&core, id(&mv).parse().unwrap(), false).await.unwrap();
    assert_eq!((again["status"].as_str(), again["changed"].as_bool()), (Some("done"), Some(false)), "{again}");
    assert_eq!(moves(), 1, "повтор не переносит второй раз");
    // Живая аренда (выполнение идёт) — не перехватывается; просроченная — забирается и доводится.
    sqlx::query("UPDATE directory_operations SET status = 'running', started_at = now(), finished_at = NULL WHERE id = $1::uuid")
        .bind(id(&mv))
        .execute(&pool)
        .await
        .unwrap();
    let busy = pult_helpdesk::access::run_operation(&core, id(&mv).parse().unwrap(), false).await;
    assert!(busy.is_err(), "аренда жива — второе выполнение не начинается: {busy:?}");
    let (_, v) = eng1.get(&format!("{OPS}/{}", id(&mv))).await;
    assert_eq!(v["status"], "running", "{v}");
    sqlx::query("UPDATE directory_operations SET started_at = now() - interval '1 hour' WHERE id = $1::uuid")
        .bind(id(&mv))
        .execute(&pool)
        .await
        .unwrap();
    let taken = pult_helpdesk::access::run_operation(&core, id(&mv).parse().unwrap(), false).await.unwrap();
    assert_eq!((taken["status"].as_str(), taken["changed"].as_bool()), (Some("done"), Some(false)), "{taken}");
    assert_eq!(moves(), 1);
    // Вне области — запрет; в ту же OU и не DN — отказ.
    let (code, e) =
        eng1.post(OPS, body("user.move", &ivanov_p, json!({"to_ou": format!("OU=Other,{BASE_DN}")}), key())).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "вне области: {e}");
    let (code, e) = eng1.post(OPS, body("user.move", &ivanov_p, json!({"to_ou": users_ou}), key())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "та же OU: {e}");
    let (code, e) = eng1.post(OPS, body("user.move", &ivanov_p, json!({"to_ou": "Склад"}), key())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "не DN: {e}");
    // Имя занято в целевой OU — понятная ошибка, без суффиксов.
    let (code, mv) = eng1.post(OPS, body("user.move", &kozlov_p, json!({"to_ou": new_ou}), key())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{mv}");
    pump(&core).await;
    let (_, v) = eng1.get(&format!("{OPS}/{}", id(&mv))).await;
    assert_eq!(v["status"], "failed", "{v}");
    assert!(v["error"].as_str().unwrap().contains("уже есть объект с таким именем"), "{v}");
    assert_eq!(v["revertible"], false, "AD отклонил перенос — возвращать нечего: {v}");
    assert_eq!(moves(), 1);
    assert_eq!(dir.user_dn("kozlov"), Some(format!("CN=Козлов Козьма,{users_ou}")));
    // Привилегированная учётка — отказ сразу.
    let (code, e) = eng1.post(OPS, body("user.move", &boss_p, json!({"to_ou": new_ou}), key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("protected_account")), "{e}");
    let (code, e) = eng1.post(OPS, body("user.offboard", &boss_p, json!({}), key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("protected_account")), "{e}");
    // Свою учётку — нет.
    let (code, _) = eng1.post(OPS, body("user.offboard", &eng1_p, json!({}), key())).await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // --- Увольнение: заявка «Увольнение сотрудника», выданные доступы ---
    let (_, site) =
        admin.post("/api/admin/sites", json!({"name": "Офис А", "timezone": "Europe/Moscow", "is_active": true})).await;
    let site = id(&site);
    let (code, r) = admin.put(&format!("/api/admin/sites/{site}/engineers"), json!({"l1": [u1, u2], "l2": []})).await;
    assert!(code.is_success(), "{r}");
    let (_, cats) = admin.get("/api/helpdesk/categories").await;
    let cat = cats[0]["id"].clone();
    let admin_cookies = admin.cookies.clone();
    let ticket = |template: Option<Value>| {
        let mut admin = Browser { app: app.clone(), cookies: admin_cookies.clone() };
        let body = json!({"title": "Увольнение", "site_id": site, "category_id": cat, "template_id": template});
        async move {
            let (code, t) = admin.post("/api/helpdesk/tickets", body).await;
            assert_eq!(code, StatusCode::CREATED, "{t}");
            t["number"].as_i64().unwrap()
        }
    };
    let (_, tpls) = admin.get("/api/helpdesk/templates").await;
    let tpl = tpls.as_array().unwrap().iter().find(|t| t["name"] == "Увольнение сотрудника").unwrap()["id"].clone();
    let n_off = ticket(Some(tpl)).await;
    let (_, card) = eng1.get(&format!("/api/helpdesk/tickets/{n_off}")).await;
    let items = card["checklist"].as_array().unwrap();
    assert!(!items.iter().any(|i| i["action"] == "directory.disable"), "отключение заменено увольнением: {card}");
    let item = items
        .iter()
        .find(|i| i["action"] == "directory.offboard")
        .unwrap_or_else(|| panic!("в шаблоне «Увольнение сотрудника» нет пункта «Уволить в AD»: {card}"))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (code, e) =
        eng1.post(&format!("/api/helpdesk/tickets/{n_off}/checklist/{item}/run"), json!({"login": "ivanov"})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "пункт увольнения — формой: {e}");
    // Номер заявки — только у того, кто может работать с заявками (номер попадает в описание и журнал).
    let (code, e) =
        hr.post(OPS, body("user.move", &kozlov_p, json!({"to_ou": users_ou, "ticket_number": n_off}), key())).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "кадровик без права на заявки: {e}");
    let (code, e) = hr.post(OPS, body("user.move", &kozlov_p, json!({"to_ou": users_ou}), key())).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "без номера — дальше, до проверки OU: {e}");
    // Выданные через Pult доступы: группа, принтер (группы области) и ручной ресурс.
    let mut granted = Vec::new();
    for (kind, name, group) in [
        ("ad_group", "Склад", Some(sklad.clone())),
        ("printer", "Принтер 2 этаж", Some(prn.clone())),
        ("manual", "Пропуск в архив", None),
    ] {
        let res: Uuid = sqlx::query_scalar(
            "INSERT INTO access_resources (kind, name, group_dn, owner_id) VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(kind)
        .bind(name)
        .bind(&group)
        .bind(mgr_p)
        .fetch_one(&pool)
        .await
        .unwrap();
        let n = ticket(None).await;
        let req: Uuid = sqlx::query_scalar(
            "INSERT INTO access_requests (ticket_id, resource_id, person_id, status, granted_at, granted_kind, granted_group_dn)
             SELECT id, $2, $3::uuid, 'done', now(), $4, $5 FROM tickets WHERE number = $1 RETURNING id",
        )
        .bind(n)
        .bind(res)
        .bind(&ivanov_p)
        .bind(kind)
        .bind(&group)
        .fetch_one(&pool)
        .await
        .unwrap();
        granted.push(req);
    }
    let offboard = |key: String| {
        body(
            "user.offboard",
            &ivanov_p,
            json!({"ticket_number": n_off, "checklist_item_id": item, "offboard_date": "2026-03-05"}),
            key,
        )
    };
    let (code, op) = eng1.post(OPS, offboard(key())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{op}");
    assert_eq!((op["status"].as_str(), op["approval"].as_str()), (Some("approval"), Some("pending")), "{op}");
    let description = format!("Уволен 05.03.2026, заявка #{n_off}");
    assert_eq!(op["params"]["offboard"]["description"], json!(description), "{op}");
    assert_eq!(op["params"]["offboard"]["archive_ou"], json!(fired));
    assert!(notified(u2, "directory.offboard_approval").await, "согласующему — уведомление");
    assert!(!notified(u1, "directory.offboard_approval").await, "запросившему — нет");
    let (code, e) = eng1.post(OPS, offboard(key())).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("already_requested")), "{e}");
    let (code, list) = eng2.get("/api/directory/approvals").await;
    assert_eq!(code, StatusCode::OK, "{list}");
    assert!(list.as_array().unwrap().iter().any(|o| o["id"] == op["id"]), "в «Согласованиях»: {list}");
    // Без согласования не выполняется; своё не согласовать.
    let before = modifies();
    pump(&core).await;
    assert_eq!(modifies(), before);
    let (_, v) = eng1.get(&format!("{OPS}/{}", id(&op))).await;
    assert_eq!(v["status"], "approval");
    let decision = format!("{OPS}/{}/decision", id(&op));
    let (code, e) = eng1.post(&decision, json!({"approve": true})).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("own_operation")), "{e}");

    // --- Согласовано; ошибка на середине (архивной OU нет в AD): состояние в тексте ошибки ---
    let (code, d) = eng2.post(&decision, json!({"approve": true, "comment": "Приказ подписан"})).await;
    assert_eq!((code, d["status"].as_str()), (StatusCode::OK, Some("queued")), "{d}");
    assert!(notified(u1, "directory.offboard_decided").await);
    pump(&core).await;
    let (_, v) = eng1.get(&format!("{OPS}/{}", id(&op))).await;
    assert_eq!(v["status"], "failed", "{v}");
    let err = v["error"].as_str().unwrap();
    for part in ["учётка отключена", "из групп убрана: 3 из 4", "описание записано", "не перенесена", "Повторить"]
    {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert_eq!(v["params"]["offboard"]["done"]["privileged"].as_array().map(Vec::len), Some(1), "{v}");
    let ivanov_dn = format!("CN=Иванов Иван,{users_ou}");
    let fake = |login: &str| dir.snapshot().into_iter().find(|u| u.sam == login).unwrap();
    assert!(fake("ivanov").uac & 2 != 0, "отключена");
    for g in ["Склад", "Бухгалтерия", "PRN-2"] {
        assert!(!dir.members(g).iter().any(|m| m.eq_ignore_ascii_case(&ivanov_dn)), "убрана из {g}");
    }
    assert!(dir.members("Чужая").iter().any(|m| m.eq_ignore_ascii_case(&ivanov_dn)), "группа вне области не тронута");
    assert!(
        dir.members("Админы склада").iter().any(|m| m.eq_ignore_ascii_case(&ivanov_dn)),
        "привилегированная группа не тронута"
    );
    assert_eq!(fake("ivanov").extra.get("description"), Some(&description));
    let (_, card) = eng1.get(&format!("/api/helpdesk/tickets/{n_off}")).await;
    let it = card["checklist"].as_array().unwrap().iter().find(|i| i["id"] == json!(item)).unwrap().clone();
    assert!(it["done_at"].is_null(), "пункт не выполнен: {it}");
    let retry = format!("{OPS}/{}/retry", id(&op));
    // Согласование старше 7 дней — «Повторить» нельзя, нужно новое.
    sqlx::query("UPDATE directory_operations SET decided_at = now() - interval '8 days' WHERE id = $1::uuid")
        .bind(id(&op))
        .execute(&pool)
        .await
        .unwrap();
    let (code, e) = eng1.post(&retry, json!({})).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("approval_stale")), "{e}");
    sqlx::query("UPDATE directory_operations SET decided_at = now() WHERE id = $1::uuid")
        .bind(id(&op))
        .execute(&pool)
        .await
        .unwrap();
    // Учётку перенесли после согласования (DN другой и не в архиве) — тоже нужно новое согласование.
    sqlx::query("UPDATE ad_accounts SET dn = $1 WHERE sam_account_name = 'ivanov'")
        .bind(format!("CN=Иванов Иван,{new_ou}"))
        .execute(&pool)
        .await
        .unwrap();
    let (code, e) = eng1.post(&retry, json!({})).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("approval_stale")), "{e}");
    sqlx::query("UPDATE ad_accounts SET dn = $1 WHERE sam_account_name = 'ivanov'")
        .bind(&ivanov_dn)
        .execute(&pool)
        .await
        .unwrap();
    // Пока ждёт согласования второй запрос — повтор первого упирается в «одно незавершённое увольнение».
    let (code, second) = eng1.post(OPS, offboard(key())).await;
    assert_eq!((code, second["status"].as_str()), (StatusCode::ACCEPTED, Some("approval")), "{second}");
    let (code, e) = eng1.post(&retry, json!({})).await;
    assert_eq!((code, e["error"].as_str()), (StatusCode::BAD_REQUEST, Some("already_requested")), "{e}");
    let (code, d) =
        eng2.post(&format!("{OPS}/{}/decision", id(&second)), json!({"approve": false, "comment": "Дубль"})).await;
    assert_eq!(code, StatusCode::OK, "{d}");
    // «Повторить» сверяет факт: учётку между запусками снова включили и добавили в группу области — отключает и
    // убирает; описание и уже убранные группы второй раз не пишутся.
    dir.add_ou(&fired);
    dir.enable("ivanov");
    dir.add_group_in("Новая", &group_ou, &["ivanov"]);
    let written = modifies();
    let (code, r) = eng1.post(&retry, json!({})).await;
    assert_eq!((code, r["status"].as_str()), (StatusCode::ACCEPTED, Some("queued")), "{r}");
    pump(&core).await;
    let (_, v) = eng1.get(&format!("{OPS}/{}", id(&op))).await;
    assert_eq!((v["status"].as_str(), v["verified"].as_bool()), (Some("done"), Some(true)), "{v}");
    assert_eq!(modifies(), written + 2, "только отключение и новая группа");
    assert!(fake("ivanov").uac & 2 != 0, "снова отключена");
    assert!(dir.members("Новая").is_empty(), "убрана из новой группы области");
    assert_eq!(moves(), 2);
    let archived_dn = format!("CN=Иванов Иван,{fired}");
    assert_eq!(dir.user_dn("ivanov"), Some(archived_dn.clone()));
    assert_eq!(account_dn("ivanov").await, archived_dn);
    let a = audit("directory.user.offboard").await;
    assert_eq!(a["params"]["offboard"]["done"]["groups"].as_array().map(Vec::len), Some(5), "список «до»: {a}");
    assert_eq!(a["before"]["dn"], json!(ivanov_dn), "{a}");
    assert_eq!(a["before"]["enabled"], json!(true), "«было» — до первого шага: {a}");
    // Сотрудник — в архиве, вход в Pult закрыт.
    let archived: bool = sqlx::query_scalar("SELECT is_archived FROM persons WHERE id = $1::uuid")
        .bind(&ivanov_p)
        .fetch_one(&pool)
        .await
        .unwrap();
    let active: bool = sqlx::query_scalar("SELECT is_active FROM users WHERE id = $1")
        .bind(ivanov_user)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(archived && !active, "архив справочника и отключённый пользователь");
    // Доступы: через группы — забраны сразу, ручной — отзыв роботу.
    let states: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT status, revoke_reason FROM access_requests WHERE id = ANY($1) ORDER BY created_at, id")
            .bind(&granted)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(states[0], ("revoked".to_string(), Some("offboard".to_string())), "{states:?}");
    assert_eq!(states[1], ("revoked".to_string(), Some("offboard".to_string())), "{states:?}");
    assert_eq!(states[2].1.as_deref(), Some("offboard"), "{states:?}");
    // Отчёт о выданном — в заявке и руководителю; пункт чек-листа выполнен.
    let comments: Vec<String> = sqlx::query_scalar(
        "SELECT c.body FROM ticket_comments c JOIN tickets t ON t.id = c.ticket_id WHERE t.number = $1 ORDER BY c.created_at",
    )
    .bind(n_off)
    .fetch_all(&pool)
    .await
    .unwrap();
    let report = comments.iter().find(|c| c.starts_with("Что было выдано")).unwrap_or_else(|| panic!("{comments:?}"));
    for part in [
        "Склад",
        "Бухгалтерия",
        "PRN-2",
        "Новая",
        "Чужая",
        "Привилегированные группы (Pult их не меняет — уберите вручную): Админы склада",
        "«Принтер 2 этаж» — забран",
        "«Пропуск в архив» — отзыв",
        "заявка #",
    ] {
        assert!(report.contains(part), "{part}: {report}");
    }
    assert!(comments.iter().any(|c| c.contains("Сотрудник уволен в AD")), "{comments:?}");
    assert!(notified(mgr_user, "directory.offboard_report").await, "отчёт руководителю");
    // Руководителю — без номеров чужих заявок и без групп вне области записи.
    let note: Value = sqlx::query_scalar(
        "SELECT payload FROM notifications WHERE user_id = $1 AND kind = 'directory.offboard_report' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(mgr_user)
    .fetch_one(&pool)
    .await
    .unwrap();
    let text = note["text"].as_str().unwrap_or_else(|| panic!("{note}"));
    assert!(text.contains("Склад") && text.contains("«Пропуск в архив»"), "{text}");
    for part in ["заявка #", "Чужая", "Админы склада"] {
        assert!(!text.contains(part), "{part}: {text}");
    }
    assert!(note.get("ticket").is_none(), "{note}");
    let (_, card) = eng1.get(&format!("/api/helpdesk/tickets/{n_off}")).await;
    let it = card["checklist"].as_array().unwrap().iter().find(|i| i["id"] == json!(item)).unwrap().clone();
    assert!(it["done_at"].is_string(), "пункт выполнен: {it}");

    // --- В архиве: только чтение и возврат переносом ---
    let (code, e) = eng1.post(OPS, body("user.enable", &ivanov_p, json!({}), key())).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "учётку в архиве не включить: {e}");
    let (code, acc) = eng1.get(&format!("/api/directory/persons/{ivanov_p}/account")).await;
    assert_eq!(code, StatusCode::OK, "{acc}");
    assert_eq!((acc["archived"].as_bool(), acc["can_offboard"].as_bool()), (Some(true), Some(false)), "{acc}");
    assert!(acc["move_targets"].as_array().unwrap().contains(&json!(users_ou)), "{acc}");
    assert!(!acc["move_targets"].as_array().unwrap().contains(&json!(fired)), "{acc}");
    // Возврат из архива — отдельное право `directory.user.restore` (у роли — только перенос): запрет.
    let (code, e) = eng1.post(OPS, body("user.move", &ivanov_p, json!({"to_ou": users_ou}), key())).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "возврат без права: {e}");
    let (code, b) = admin
        .put(
            "/api/admin/roles/offboard/permissions",
            json!({"permissions": ["directory.user.offboard", "directory.user.move", "directory.user.enable",
                                   "directory.account.view", "directory.user.restore"]}),
        )
        .await;
    assert!(code.is_success(), "{b}");
    let (code, mv) = eng1.post(OPS, body("user.move", &ivanov_p, json!({"to_ou": users_ou}), key())).await;
    assert_eq!(code, StatusCode::ACCEPTED, "{mv}");
    pump(&core).await;
    let (_, v) = eng1.get(&format!("{OPS}/{}", id(&mv))).await;
    assert_eq!(v["status"], "done", "{v}");
    assert_eq!(dir.user_dn("ivanov"), Some(ivanov_dn.clone()), "возвращена из архива");

    // --- Шаг сценария `ad.offboard`: с правом у роли «Робот» — тоже через согласование вторым человеком ---
    sqlx::query(
        "INSERT INTO role_permissions (role_id, permission) SELECT id, 'directory.user.offboard' FROM roles WHERE code = 'robot'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (code, s) = admin
        .post(
            "/api/admin/helpdesk/scenarios",
            json!({"name": "Увольнение", "steps": [{"kind": "ad.offboard", "title": "Уволить",
                   "params": {"person": {"from": "const", "value": sidorov_p}}}]}),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{s}");
    let n_scn = ticket(None).await;
    let (code, b) = admin.post(&format!("/api/helpdesk/tickets/{n_scn}/assign"), json!({"assignee_id": u1})).await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{b}");
    let (code, b) =
        eng1.post(&format!("/api/helpdesk/tickets/{n_scn}/scenarios"), json!({"scenario_id": id(&s)})).await;
    assert_eq!(code, StatusCode::CREATED, "{b}");
    pump(&core).await;
    let robot_op: (Uuid, String) = sqlx::query_as(
        "SELECT id, status FROM directory_operations WHERE robot AND kind = 'user.offboard' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(robot_op.1, "approval", "робот тоже ждёт согласования");
    assert_eq!(dir.user_dn("sidorov"), Some(format!("CN=Сидоров Сидор,{users_ou}")), "до согласования — без изменений");
    let decision = format!("{OPS}/{}/decision", robot_op.0);
    let (code, e) = eng1.post(&decision, json!({"approve": true})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "за кого действует робот — не согласует: {e}");
    let (code, d) = eng2.post(&decision, json!({"approve": true})).await;
    assert_eq!(code, StatusCode::OK, "{d}");
    pump(&core).await;
    let (_, runs) = eng1.get(&format!("/api/helpdesk/tickets/{n_scn}/scenarios")).await;
    assert_eq!(runs[0]["status"], "done", "{runs}");
    assert_eq!(dir.user_dn("sidorov"), Some(format!("CN=Сидоров Сидор,{fired}")));
    assert!(!dir.members("Склад").iter().any(|m| m.contains("Сидоров")));
    // «Продолжить» нажал согласовавший: робот по-прежнему действует за запросившего, а не за него.
    sqlx::query("UPDATE directory_operations SET status = 'failed', finished_at = now() WHERE id = $1")
        .bind(robot_op.0)
        .execute(&pool)
        .await
        .unwrap();
    let r = pult_directory::create::retry_robot(&core, u2, robot_op.0).await.unwrap();
    assert_eq!(r.status, "queued");
    let on_behalf: Option<Uuid> = sqlx::query_scalar("SELECT on_behalf_of FROM directory_operations WHERE id = $1")
        .bind(robot_op.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(on_behalf, Some(u1), "не подменён на согласовавшего");
    pump(&core).await;
    let status: String = sqlx::query_scalar("SELECT status FROM directory_operations WHERE id = $1")
        .bind(robot_op.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "done");
}
