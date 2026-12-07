# Изменения · Changelog · 变更记录

Формат — [Keep a Changelog](https://keepachangelog.com/ru/1.1.0/), версии — [SemVer](https://semver.org/lang/ru/).
До версии 1.0 возможны несовместимые изменения настроек и API; миграции базы всегда применяются автоматически.

Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), versions: [SemVer](https://semver.org/).
Before version 1.0, settings and the API may change incompatibly; database migrations are always applied
automatically.

格式：[Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号：[SemVer](https://semver.org/lang/zh-CN/)。
1.0 版本之前，设置和 API 可能出现不兼容的变更；数据库迁移始终自动执行。

## 0.4.0 — 2026-12-07

### Русский

При включении учётки AD и сбросе пароля Пульт проверяет вложенные и основные группы. Если основную группу определить не удалось, операция отклоняется. Обновлены зависимости serde_json и pin-project-lite.

**Источник кадровых событий** (ADR-0008, этап Р5)

- **«Кадровые события»** (права `helpdesk.hr.events` и `helpdesk.hr.manage`, по умолчанию выключено): приём,
  увольнение и перевод приходят из кадровой системы по API или из CSV и становятся заявками с типовым сценарием.
  Робот ничего не меняет без согласования; без источника всё работает как раньше.
- Ключ кадровой системы умеет только подавать события: со сроком, отзывом и ограничением частоты. Токены API
  по-прежнему только читают. Сценарий, группы и OU источник не выбирает, второго
  инженера его руководитель не заменяет.
- Повтор события не создаёт вторую заявку. Сотрудник находится по табельному номеру, а не по ФИО; сомнения,
  служебные, привилегированные учётки и суперадминистраторы — на разбор человеку.
- Событий больше суточного предела — заявки ждут подтверждения администратора. Отмена и перенос даты останавливают
  сценарий, который ещё ничего не менял; если изменения начаты — запись в заявке и уведомление, без отката.
- CSV: UTF-8 и Windows-1251, проверка с ошибками по строкам до применения.
- Миграция `20261214000000_hr_events.sql`. Подробно — `docs/hr-events.md`.

**Исправлено: отключение и включение учётки через Pult**

- Учётку отключили через Pult (или её состояние обновилось при просмотре карточки) — сотрудник оставался в
  справочнике, а после «Включить» его пользователь мог остаться выключенным. Теперь ближайшая синхронизация уводит
  сотрудника в архив и закрывает сеансы, а после включения возвращает. Архив, куда отправил человек, не трогается.
- Миграция `20261213000000_ad_applied_state.sql` сразу никого не архивирует. Тех, кого отключили через Pult до
  обновления и кто остался в справочнике, отправьте в архив вручную.

**Триггеры по событиям AD и сверка доступа** (ADR-0008, этап Р4)

- **«События AD»** (право `directory.manage`, по умолчанию всё выключено): учётка истекла, давно не входили,
  отключена в AD вручную, а доступ остался. Событие — строка отчёта или заявка со сценарием, где робот ждёт
  согласования; молча не меняется ничего. Срок продлили или учётку включили, пока заявка ждала, — сценарий
  прекращается: перед каждым изменением учётка читается из AD заново.
- Один факт — одно событие. Включение триггера снимает точку отсчёта, неполная синхронизация не разбирается, выше
  суточного предела — одно предупреждение вместо заявок. Сделанное Pult, служебные и привилегированные учётки — не
  события.
- **«Сверка доступа с AD»** — владелец ресурса видит, у кого доступ есть в группе AD, но не выдан через Pult. AD
  только читается.
- У шага «Забрать доступ» — «Весь выданный доступ»: согласующий видит список, выданное позже остаётся. Два новых типовых сценария для триггеров, выключены.
- Миграция `20261212000000_ad_triggers.sql`; после обновления пройдёт одна полная синхронизация с AD. Подробно —
  `docs/directory.md`.
- Исправлено: перенос учётки, завершённый повтором после обрыва, виден в отчёте как выполненный и его можно вернуть.

**Типовые сценарии робота** (ADR-0008, этап Р3)

- **Поставляются выключенными** вместе с категориями каталога услуг (тоже выключены), тексты — на языке установки:
  «Приём сотрудника», «Увольнение сотрудника», «Перевод сотрудника», «Временный сотрудник или подрядчик». Чтобы
  включить — проверьте шаги, сохраните сценарий (автозапуски пойдут от вашего имени), включите его и категорию. В
  списке — значок «Типовой»; «Сделать копию» — свой сценарий с теми же шагами.
- **Новые шаги:** «Изменить карточку» (подразделение — явно или из профиля, должность, кабинет, руководитель —
  операцией `user.update`, пустые значения не пишутся), «Сменить профиль» (группы прежнего профиля → группы нового), «Принтеры кабинета»
  (ресурсы-группы — запросом доступа, остальные — пунктом чек-листа). У «Выдать доступ» — срок, у «Срока действия
  учётки» — сдвиг в днях.
- **«Новая учётка»** — источник «сотрудника» шага: учётка, созданная раньше в этом запуске.
- **Условие шага** — поле формы: не заполнено — шаг пропускается.
- Руководителя согласования можно взять из поля формы «Сотрудник»; такое согласование не открывает шаги AD с
  целью из формы — для них по-прежнему нужно согласование второго инженера.
- «Перевод» меняет и подразделение (`department`) — по новому профилю. Если в справочнике уже новое
  подразделение, смена профиля останавливается с понятной ошибкой (или укажите прежнее подразделение в форме).
  «Продолжить» смены профиля доделывает список операций первого выполнения, без повторов.
- Согласующий видит, что согласует: в тексте — ФИО, профиль, должность и кабинет; в предпросмотре — профиль и группы.
- Служебные учётки Pult (чтения и записи) не меняет ни одна операция, кроме разблокировки; узнаются по DN, UPN или
  логину из настроек домена.
- Роли «Робот» для типовых сценариев нужны разрешения `directory.user.edit`, `.flags`, `.create`, `.enable`,
  `.offboard` — сами они не выдаются.
- Миграция `20261210000000_typical_scenarios.sql`. Подробно — `docs/scenarios.md`.

**Сценарии робота исполнения** (ADR-0008, этап Р2)

- **«Сценарии робота»** (право `helpdesk.scenario.manage`, по умолчанию — суперадминистратор): шаги без кода —
  создать учётку AD по профилю, включить, отключить, срок действия, атрибуты, группы, выдать и забрать доступ,
  согласование (руководитель, владелец ресурса, второй инженер), пункт чек-листа, уведомление, ожидание даты,
  проверка ПК по инвентаризации, решение заявки. Параметры — поля заявки, поля формы каталога услуг (новые типы
  полей «Дата» и «Сотрудник») или константы; типы проверяются при сохранении. Изменённые шаги — новая версия,
  начатые запуски идут по своей. Предпросмотр по номеру заявки ничего не пишет.
- **Запуск:** из карточки заявки (право `helpdesk.scenario.run` — инженер, суперадминистратор), шаблоном, формой
  каталога услуг («Сценарий при создании заявки») и действием правила «Запустить сценарий».
- **Робот действует от имени человека** (запустившего, автора версии или нажавшего «Продолжить») — с
  пересечением прав роли «Робот» и этого человека. Для операций AD сверх групп добавьте роли «Робот» нужные
  разрешения `directory.*`; предпросмотр предупредит, чего не хватает.
- **Выполнение:** каждый шаг — своя задача очереди со своим ключом, повторная доставка ничего не повторяет;
  ожидания задачу не держат. Ошибка останавливает сценарий: видно, что сделано и что нет, — «Продолжить» с места
  остановки или «Отменить сценарий». «Остановить робота» замораживает и сценарии, лимит в час — общий с выдачей
  доступа. Шаг больше «Порога массового шага» (по умолчанию 10 объектов) ждёт согласования второго инженера.
- **Временный пароль** новой учётки один раз видит исполнитель пункта «Выдать ПК и пароль», пока пункт не
  выполнен; пароль учётки робота хранится 14 дней. В ленту и письма он не попадает.
- **Защита от заявителя:** сотрудник шага AD или доступа из формы или заявки — только после шага «Согласование»
  (кроме выдачи доступа самому заявителю); получатели и согласующие — только константы; выдача доступа — всегда
  через владельца ресурса, после его согласования робот выдаёт сразу; свою учётку через робота не поменять;
  заявитель, запустивший и сотрудники шагов не согласуют. Порог массового шага — на весь запуск, лимит в час — по
  операциям. Автозапуск — один раз на заявку, правилом — только при создании.
- Ошибки AD в ленте и операциях — без внутренних подробностей каталога.
- Миграция `20261208000000_scenarios.sql`. Подробно — `docs/scenarios.md`.

**Робот исполнения: выдача и отзыв доступа** (ADR-0008, этап Р1)

- **Типы ресурсов доступа:** группа AD, принтер (группа `PRN-…`), папка (путь и группа), программа (группа и
  название — в «Мои доступы» видно, установлена ли она на ПК), внешняя система (вебхук расширению, ответ через
  API), вручную (пункт чек-листа). Тип «Прочее» с группой AD стал «Папкой» (доступ выдаётся той же группой),
  без группы — «Вручную».
- **Робот** выдаёт согласованный доступ от своего имени: системная роль «Робот» только с разрешениями
  `directory.group.add_member` и `directory.group.remove_member`, те же проверки прав и областей AD, что у человека.
  В аудите — робот, ресурс, запрос и кто согласовал.
- **«Настройки → Робот исполнения»:** «Робот выдаёт доступ после согласования» (по умолчанию выключено),
  «Остановить робота», лимит шагов в час, последние действия. В заявке — «Передать роботу».
- **«Забрать доступ»** — сотрудник в «Мои доступы», владелец ресурса в «Согласованиях». Состояние «Выдан /
  Забран / ошибка» и история выдачи.
- **Временный доступ:** «Доступ до» в заявке или при согласовании; за сутки — напоминание сотруднику и владельцу,
  в срок робот забирает доступ сам.
- **Принтеры:** у типа «Принтер / МФУ» поля MAC, очередь печати и группа AD. «Настройки → Принтеры и группы»:
  предлагаемые очереди и группы `PRN-…`, сверка с AD, выгрузка CSV. Скрипт `deploy/ad/new-printer-groups.ps1`
  создаёт недостающие группы (по умолчанию — предпросмотр). Пункт чек-листа «Подключить принтеры кабинета».
- **Импорт папок из CSV** с предпросмотром и сверкой групп с AD; `deploy/ad/export-gpp-shortcuts.ps1` выгружает
  ярлыки папок из GPO (только чтение).
- **Надёжность выдачи:**
  - Отзыв идёт тем путём, которым доступ выдан (группа, тип, расширение запоминаются при выдаче): правка ресурса
    его не ломает.
  - Если та же группа выдана сотруднику по другой действующей заявке (продление, принтер и папка с одной группой),
    отзыв закрывает запрос без изменения AD — в ленте видно, по какой заявке группа остаётся.
  - Перед выдачей робот проверяет, что запрос согласован, заявка открыта и ресурс включён; закрытую заявку робот
    не переоткрывает — пункт чек-листа шага доступа можно отметить и в ней.
  - Расширение отвечает на вебхук в течение 72 часов (позже — `410`), иначе шаг завершается ошибкой. Вебхук
    доступа несёт `sent_at` в подписанном теле и заголовок `X-Pult-Timestamp`.
  - «Повторить» шаг с ошибкой — инженер, владелец ресурса или администратор ресурсов; «Сбросить шаг», если он
    завис, — администратор ресурсов. Неудачный отзыв по сроку повторяется сам (до трёх раз, не чаще раза в час),
    о нём узнают владелец ресурса и администраторы ресурсов.
  - Заявителю — обобщённая причина ошибки, полный текст — инженеру, владельцу и администратору ресурсов.
  - Владелец может согласовать бессрочно, стерев срок из заявки. Сотрудник забирает у себя не больше 20 доступов
    в час. Форма настроек робота не запускает остановленного робота — для этого «Запустить робота».
- Группы ресурсов должны быть в «Active Directory: изменения → Группы, куда можно добавлять»; ресурс с другой
  группой сохраняется с предупреждением.

**Принтеры и сетевые ярлыки ПК в инвентаризации агента** (ADR-0008, этап Р1; агент только читает)

- Агент для Windows присылает вместе с оборудованием принтеры ПК (имя, порт или IP порта TCP/IP, драйвер,
  подключён ли с сервера печати `\\сервер\очередь`, по умолчанию ли, общий доступ и имя общего ресурса) и
  сетевые ярлыки `.lnk` рабочего стола (общего и вошедших пользователей) и сетевые диски вошедших пользователей —
  чтением реестра и файлов, без запуска процессов от имени пользователей. Рабочий стол — только локальная папка
  профиля из `HKLM` (не ссылка); рабочий стол, перенаправленный на сервер, не читается. Пользователь без
  определимого имени пропускается. Не больше 500 принтеров, 100 ярлыков и дисков на пользователя и 500 всего.
- Карточка ПК: блоки «Принтеры» и «Сетевые ярлыки и диски». Агент старой версии их не присылает — «нет данных».
- «Мои доступы», согласования и запрос доступа в заявке: подключён ли принтер на ПК сотрудника (очередь ресурса
  или адрес принтера из «Оборудования»: IP или имя узла) и есть ли ярлык или диск на папку, внутри неё или выше —
  «да», «нет» или «нет данных». Это только отметки: подключения и ярлыки задаёт сам пользователь, доступы по ним
  не выдаются и не снимаются.
- Пункт чек-листа «Подключить принтеры кабинета» показывает, какие принтеры кабинета уже есть на ПК сотрудника.
- «Настройки → Принтеры и группы»: сверка с очередями сервера печати (ПК с агентом и общими принтерами) — очередь
  есть, очереди нет, IP очереди другой, очередь найдена по IP под другим именем; очереди без принтера в
  «Оборудовании» — отдельным списком с группой `PRN-…` (с «Проверить в AD» — есть ли группа).

**Создание учётки AD** (ADR-0007, этап 2)

- Операция `user.create`, разрешение `directory.user.create` (по умолчанию — суперадминистратор; роли «Робот» не
  выдаётся). Кнопка «Создать учётку AD» — в карточке сотрудника справочника без учётки и у нового пункта чек-листа
  «Создать учётку AD» шаблона «Новый сотрудник».
- «Настройки → Active Directory: изменения»: OU для создания учёток (пусто — создание недоступно; встроенные
  контейнеры не допускаются), суффиксы UPN, шаблон логина (по умолчанию `{f}.{last}` с транслитерацией:
  Иван Иванов → `i.ivanov`), «Создание — только после согласования» (включено по умолчанию). Профили учётки:
  подразделение и должность → OU, группы, атрибуты, суффикс UPN.
- Предпросмотр без записи: DN, логин, UPN, группы. Логин и UPN уникальны по домену, имя — в OU; занятые —
  следующий номер (`i.ivanov2`), какие именно заняты — не сообщается. Не больше 30 предпросмотров в минуту.
- Согласование вторым человеком с тем же разрешением в «Согласованиях»: согласующий видит сотрудника, согласованные
  имена запоминаются (смена перед записью — в аудит и в заявку). Некому согласовать — запрос отклоняется сразу.
  Без согласования — уведомление суперадминистраторам.
- Запись по шагам: создание отключённой учётки, пароль по LDAPS, включение и «сменить пароль при входе», группы,
  повторное чтение. Сбой на середине — «учётка создана, но отключена», без удаления; «Повторить» (автор или
  администратор каталога) продолжает только с учёткой, созданной этой операцией (`objectGUID`), и только пока ею
  не пользовались; пароль задаётся один раз. Две выполняемые операции не займут одно имя. Временный пароль —
  запросившему, один раз, после успеха.
- Связь с сотрудником — только с правом править справочник и при совпадении ФИО; одно незавершённое создание
  на сотрудника. Не удалось сразу прочитать учётку — связь установит ближайшая синхронизация.
- После создания — учётка в каталоге портала, связана с сотрудником, пункт чек-листа выполнен. В шаблоне «Новый
  сотрудник» пункт «Учётная запись в AD» (включение) заменён на «Создать учётку AD».
- Жёсткие запреты: встроенные контейнеры (теперь и для операций над существующими учётками и группами), учётки с
  `adminCount = 1`, привилегированные группы по SID, `adminCount = 1`, вложенные в привилегированные и группы без
  прочитанного `objectSid` — в том числе для операции «Добавить в группу». В ФИО запрещены невидимые символы
  форматирования (смена направления текста и т. п.).
- Почтовый ящик не создаётся — только UPN.

**Группы AD** (ADR-0007, этап 3)

- Операции `group.create`, `group.update` (описание и владелец) и `group.delete`, разрешение
  `directory.group.manage` (по умолчанию — суперадминистратор). Новая страница «Группы AD»: группы из зеркала
  каталога, карточка группы с участниками (поиск, страницы), «Добавить участника» и «Убрать». Только группы области
  (OU для групп и разрешённые): остальные не показываются и не читаются (403); состав привилегированных не
  показывается и не хранится. Список сам перечитывается из AD, если зеркало пустое или старше 10 минут, «Обновить
  из AD» — с правом управлять группами и не чаще раза в 30 секунд; группа с участниками — не чаще раза в минуту.
- «Настройки → Active Directory: изменения → Группы AD»: OU для групп (пусто — операции с группами недоступны;
  встроенные контейнеры не допускаются; любая группа из этих OU разрешена для добавления и удаления участников —
  держите там только группы Pult) и «Создание группы — после согласования» (по умолчанию выключено; она же — для
  смены владельца).
- Создание: группа безопасности или рассылки, глобальная или локальная в домене; имя до 64 символов,
  `sAMAccountName` до 256, оба уникальны по домену, без невидимых символов; владелец — учётка или группа из каталога,
  не привилегированная (проверка при запросе и перед записью). Повтор после сбоя продолжает с той же группой
  (`objectGUID`, а если он не запомнен — по DN, `sAMAccountName` и типу) и вторую не создаёт; после записи —
  точечное обновление зеркала. Вторая доставка задачи не трогает выполняющуюся операцию 5 минут; прерванное
  удаление закрывается по `objectGUID`.
- Удаление — только пустой группы, не основной (`primaryGroupID`) ни для одной учётки и без ссылок из ресурсов
  доступа, профилей учётки, настроек и незавершённых операций состава (отказ со списком ссылок; пустота
  сверяется с зеркалом); всегда после согласования вторым человеком;
  в аудите — полное описание группы. Изменение — с аудитом «было/стало». Некому согласовать — понятный отказ.
- «Ресурсы доступа»: ресурс «Группа AD» можно завести вместе с новой группой — ресурс выключен и включается сам,
  когда группа создана; состояние видно в списке, «Повторить» — у неудавшегося; при отказе ресурс включается
  вручную.
- Привилегированные группы (по SID, `adminCount = 1`, вложенные) не меняются и не удаляются, их состав не меняется —
  теперь и для «Убрать из группы».
- Новая таблица-зеркало групп и их участников; миграция `20261207000000_directory_groups`. Учётке записи нужны
  права на OU для групп — см. `docs/directory.md`.

**Перенос и увольнение в AD** (ADR-0007, этап 4)

- «Переместить» (`directory.user.move`): учётка — по `objectGUID` в другую разрешённую OU с тем же именем; обе OU
  проверяются, занятое имя в целевой OU — понятный отказ без суффиксов; повтор не переносит второй раз. В аудите —
  DN «было/стало», справочник сразу с новым DN.
- «Уволить» (`directory.user.offboard`) — всегда после согласования вторым человеком (не запросившим и не самим
  увольняемым): отключить, убрать из групп области записи (список «до» запоминается), описание «Уволен ДД.ММ.ГГГГ,
  заявка #N», перенос в архивную OU. Ход отмечается; ошибка на середине говорит, что сделано, «Повторить» сверяет
  факт в AD (снова включили — отключит, добавили в группу области — уберёт) и сделанное второй раз не пишет.
  Привилегированная группа внутри области не останавливает увольнение — в отчёте «уберите вручную». Согласованию
  больше 7 дней или учётку перенесли после согласования — нужно новое; второй запрос той же учётки — отказ. После
  успеха сотрудник — в архиве справочника, вход в Pult закрыт, доступы, выданные через Pult, забираются; отчёт «что
  было выдано» (группы, доступы, принтеры) — в заявку и руководителю (ему — без номеров заявок и групп вне области).
- Без права на перенос или увольнение — отказ до обращения к AD, одинаковый для любых учёток. Номер заявки в
  операции — только с правом работать с заявками.
- Настройка «Архивная OU для уволенных»: пусто — увольнения нет; не встроенный контейнер, не пересекается с OU
  пользователей и OU для создания. Учётки в ней — только просмотр; в архив переносит только увольнение, вернуть
  оттуда — отдельное право `directory.user.restore`. Удаления учёток в Pult нет — удаляет администратор домена.
- Кнопки «Переместить» и «Уволить» — в карточке заявки и карточке сотрудника; в шаблоне «Увольнение сотрудника»
  пункт «Отключить учётную запись в AD» заменён пунктом «Уволить в AD». Шаги сценария `ad.move` и `ad.offboard`;
  роли «Робот» эти права по умолчанию не выдаются. Привилегированные и служебные учётки не переносятся и не
  увольняются.
- Миграция `20261209000000_directory_offboard`. Учётке записи для переноса нужно удаление объектов в исходной OU и
  создание в целевой — см. `docs/directory.md`.

**Откат операций и отчёт «Изменения AD»** (ADR-0007, этап 5)

- **«Вернуть»** у операции каталога (карточка заявки, страница группы, отчёт) запрашивает обратную операцию с
  основанием «Откат операции №N» и теми же проверками, что обычный запрос: право на обратный вид, область,
  служебные и привилегированные учётки, согласование. Обратимы: группа ±участник, включение и отключение, карточка
  и флаги (значения «было»), перенос (обратно), изменение группы, создание группы (удаление пустой — через
  согласование), создание учётки (отключением). Сброс пароля, разблокировка и удаление группы необратимы — кнопки
  нет, причина в ответе.
- **Возврат уволенного** — откат увольнения (`user.reinstate`, право `directory.user.restore`): из архивной OU
  обратно, описание и группы «до», включение — последним шагом. Частичное увольнение возвращает только сделанное.
  Доступы, забранные при увольнении, и группы ресурсов «Запроса доступа» не возвращаются — их запрашивают заново.
  Откат возврата — новое увольнение
  через согласование.
- Объект изменили вне Pult — показываются различия «стало после операции / сейчас в AD», откат — только после
  подтверждения. Одну операцию нельзя откатить дважды; откат отката — обычная операция. У операций появился номер.
- **Отчёт «Изменения AD»** («Отчёты», право `directory.report` или `directory.manage`): операции за период с
  фильтрами по запросившему, виду, OU и заявке; итоги — выполнено, «уже было так», не удалось, ждёт согласования,
  отклонено; выгрузка CSV до 10 000 строк с защитой от формул, выгрузка — в аудит.
- Миграция `20261211000000_directory_revert`.

### English

Account enablement and password resets now check nested and primary AD groups. The operation is refused if the primary group cannot be verified. Updated serde_json and pin-project-lite.

**HR event source** (ADR-0008, stage R5)

- **“HR events”** (`helpdesk.hr.events` and `helpdesk.hr.manage` permissions, off by default): hires, dismissals and
  transfers arrive from the HR system through the API or from a CSV file and become tickets with a shipped scenario.
  The robot changes nothing without approval; without a source everything works as before.
- The HR system key can only submit events: it has a lifetime, can be revoked and is rate limited. API tokens are
  still read-only. The source does not choose the scenario, groups or OU, and the manager
  it names does not replace the second engineer.
- A repeated event does not create a second ticket. An employee is found by employee number, not by name; doubts,
  service and privileged accounts and superadministrators go to a person for review.
- When there are more events than the daily limit, tickets wait for an administrator to confirm. A cancellation or a
  date change stops a scenario that has not changed anything yet; if changes have started, there is a ticket comment
  and a notification, with no rollback.
- CSV: UTF-8 and Windows-1251, checked with errors per row before it is applied.
- Migration `20261214000000_hr_events.sql`. Details: `docs/hr-events.md`.

**Fixed: disabling and enabling an account through Pult**

- When an account was disabled through Pult (or its state was refreshed by opening the card), the employee stayed in
  the directory, and after “Enable” their user could remain turned off. Now the next sync archives the employee and
  closes sessions, and brings them back after enabling. Employees archived by a person are left alone.
- Migration `20261213000000_ad_applied_state.sql` does not archive anyone by itself. Employees disabled through Pult
  before the update who are still in the directory have to be archived manually.

**AD event triggers and access reconciliation** (ADR-0008, stage R4)

- **“AD events”** (`directory.manage` permission, everything is off by default): account expired, no sign-in for a
  long time, disabled in AD by hand while access remains. An event is a report line or a ticket with a scenario where
  the robot waits for approval; nothing changes silently. If the account is extended or enabled while the ticket is
  waiting, the scenario stops: the account is read from AD again before every change.
- One fact is one event. Enabling a trigger takes a baseline, an incomplete sync is not processed, and above the daily
  limit there is one warning instead of tickets. Changes made by Pult, service accounts and privileged accounts are
  not events.
- **“Access reconciliation with AD”** — the resource owner sees who has access through the AD group that was not
  granted via Pult. AD is only read.
- The “Revoke access” step has “All granted access”: the approver sees the list, later grants are kept. Two new built-in scenarios for triggers, disabled.
- Migration `20261212000000_ad_triggers.sql`; one full AD sync runs after the update. Details: `docs/directory.md`.
- Fixed: an account move completed by a retry after an interruption is shown as done in the report and can be reverted.

**Shipped robot scenarios** (ADR-0008, stage R3)

- **Shipped disabled** together with their service catalog categories (also disabled), with texts in the
  installation language: “Employee onboarding”, “Employee leaving”, “Employee transfer”, “Temporary employee or
  contractor”. To enable one, check the steps, save the scenario (automatic runs will act on your behalf), then
  enable it and its category. The list shows a “Shipped” badge; “Make a copy” creates your own scenario with the
  same steps.
- **New steps:** “Update the card” (department — explicit or from the profile, position, room, manager — via
  `user.update`, empty values are not written), “Change profile” (groups of the previous profile → groups of the new one), “Room printers” (group
  resources via access requests, the rest via a checklist item). “Grant access” gets an end date, “Account
  expiration” gets a day offset.
- **“New account”** — a source for a step's employee: the account created earlier in the same run.
- **Step condition** — a form field: when it is empty, the step is skipped.
- An approval manager can come from an “Employee” form field; such an approval does not unlock AD steps whose
  target comes from the form — those still need a second engineer's approval.
- “Employee transfer” also updates the department (`department`) from the new profile. If the directory already
  shows the new department, the profile change stops with a clear error (or specify the previous department in the
  form). “Continue” on a profile change completes the operation list of the first run, without repeats.
- Approvers see what they approve: the text shows the full name, profile, position and room; the preview shows the
  profile and its groups.
- No operation except unlock changes Pult's own service accounts (read and write); they are recognized by DN, UPN or
  logon name from the domain settings.
- For the shipped scenarios the “Robot” role needs `directory.user.edit`, `.flags`, `.create`, `.enable`,
  `.offboard` — they are not granted automatically.
- Migration `20261210000000_typical_scenarios.sql`. Details: `docs/scenarios.md`.

**Execution robot scenarios** (ADR-0008, stage R2)

- **"Robot scenarios"** (permission `helpdesk.scenario.manage`, superadmin by default): code-free steps — create an AD
  account from a profile, enable, disable, expiration, attributes, groups, grant and revoke access, approval
  (manager, resource owner, second engineer), checklist item, notification, wait for a date, PC check against the
  inventory, resolve the ticket. Parameters come from ticket fields, service catalog form fields (new field types
  "Date" and "Employee") or constants; types are checked on save. Changed steps make a new version; runs already
  started keep theirs. The preview by ticket number writes nothing.
- **Start:** from the ticket card (permission `helpdesk.scenario.run` — engineer, superadmin), by template, by service
  catalog form ("Scenario when the ticket is created") and by the rule action "Run scenario".
- **The robot acts on behalf of a person** (who started it, the version author, or who clicked "Continue") — with the
  intersection of the "Robot" role and that person's permissions. For AD operations beyond groups, add the needed
  `directory.*` permissions to the "Robot" role; the preview warns about what is missing.
- **Execution:** each step is its own queue job with its own key, so redelivery repeats nothing; waits do not hold a
  job. An error stops the scenario and shows what is done and what is not — "Continue" from where it stopped or
  "Cancel scenario". "Stop the robot" freezes scenarios too; the hourly limit is shared with access grants. A step
  above the "Bulk step threshold" (10 objects by default) waits for a second engineer's approval.
- **The temporary password** of a new account is shown once to the assignee of the "Hand over the PC and password"
  item while the item is open; a robot account's password is kept for 14 days. It never goes to the feed or email.
- **Protection from the requester:** an AD or access step whose person comes from the form or the ticket needs an
  earlier "Approval" step (except granting access to the requester); recipients and approvers are values only;
  access is always approved by the resource owner and granted by the robot right after that; nobody changes their
  own account through the robot; the requester, the starter and the persons of the steps cannot approve. The bulk
  threshold applies to the whole run, the hourly limit counts operations. An automatic start happens once per
  ticket; a rule can start a scenario only on creation.
- AD errors in the feed and operations no longer show internal directory details.
- Migration `20261208000000_scenarios.sql`. Details: `docs/scenarios.md`.

**Access robot: granting and revoking access** (ADR-0008, stage R1)

- **Access resource types:** AD group, printer (`PRN-…` group), shared folder (path and group), application (group
  and name — "My access" shows whether it is installed on the PC), external system (webhook to an extension, reply
  via the API), manual (checklist item). The "Other" type with an AD group became "Shared folder" (granted by the
  same group); without a group it became "Manual".
- **The robot** grants approved access under its own identity: the system role "Robot" has only
  `directory.group.add_member` and `directory.group.remove_member`, with the same permission and AD scope checks as a
  person. The audit log records the robot, resource, request and approver.
- **"Settings → Access robot":** "The robot grants access after approval" (off by default), "Stop the robot",
  hourly step limit, recent actions. In the ticket: "Hand over to the robot".
- **"Revoke access"** — by the employee in "My access" and by the resource owner in "Approvals". Granted / revoked /
  error state and grant history.
- **Temporary access:** "Access until" in the ticket or at approval; a reminder to the employee and the owner one day
  before; the robot revokes access on the date.
- **Printers:** the "Printer / MFP" type gets MAC, print queue and AD group fields. "Settings → Printers and groups":
  proposed queues and `PRN-…` groups, AD check, CSV export. `deploy/ad/new-printer-groups.ps1` creates missing groups
  (preview by default). Checklist item "Connect the office printers".
- **Folder import from CSV** with a preview and an AD group check; `deploy/ad/export-gpp-shortcuts.ps1` exports folder
  shortcuts from a GPO (read-only).
- **Reliable delivery:**
  - Access is revoked the way it was granted (the group, type and extension are recorded at grant time), so editing a
    resource does not break revocation.
  - If the same group is granted to the employee by another active request (an extension, a printer and a folder
    sharing a group), revocation closes the request without changing AD; the ticket feed shows which request keeps
    the group.
  - Before granting, the robot checks that the request is approved, the ticket is open and the resource is enabled;
    it does not reopen closed tickets, and the access step checklist item can be checked in a closed ticket.
  - An extension must reply to the webhook within 72 hours (later replies get `410`), otherwise the step fails. Access
    webhooks carry `sent_at` in the signed body and an `X-Pult-Timestamp` header.
  - "Retry" a failed step: an engineer, the resource owner or a resource administrator; "Reset step" when it is stuck:
    a resource administrator. A failed revocation on the end date is retried automatically (up to three times, at
    most once an hour), and the resource owner and resource administrators are notified.
  - The requester sees a generic error; the full text is shown to engineers, the owner and resource administrators.
  - The owner can approve without an end date by clearing the date from the request. An employee can revoke at most
    20 of their own accesses per hour. The robot settings form does not start a stopped robot: use "Start the robot".
- Resource groups must be listed in "Active Directory: changes → Groups that accounts may be added to"; a resource
  with another group is saved with a warning.

**PC printers and network shortcuts in the agent inventory** (ADR-0008, stage R1; the agent only reads)

- The Windows agent now reports, together with the hardware, the PC printers (name, port or TCP/IP port address,
  driver, whether it is connected from a print server `\\server\queue`, default, sharing and share name), `.lnk`
  network shortcuts on the desktop (public and of signed-in users) and network drives of signed-in users. It reads
  the registry and files only and starts no processes as users. The desktop is only the local profile folder from
  `HKLM` (not a link); a desktop redirected to a server is not read. A user whose name cannot be resolved is
  skipped. At most 500 printers, 100 shortcuts and drives per user and 500 in total.
- PC card: "Printers" and "Network shortcuts and drives". Older agents do not send them: "no data".
- "My access", approvals and the access request in a ticket show whether the printer is connected on the employee's
  PC (resource queue or printer address from Assets: IP or host name) and whether there is a shortcut or drive for
  the folder, inside it or above it: "yes", "no" or "no data". These are marks only: the user creates connections
  and shortcuts themselves, so no access is granted or removed based on them.
- The checklist item "Connect the office printers" shows which office printers are already on the employee's PC.
- "Settings → Printers and groups": matching against print server queues (a PC with the agent and shared printers):
  queue exists, no queue, queue IP differs, queue found by IP under another name; queues without a printer in Assets
  are listed separately with their `PRN-…` group ("Check in AD" shows whether the group exists).

**Creating an AD account** (ADR-0007, stage 2)

- Operation `user.create`, permission `directory.user.create` (superadmin by default; never granted to the Robot
  role). The "Create AD account" button is on the card of a directory employee without an account and on the new
  "Create the AD account" checklist item of the "New employee" template.
- "Settings → Active Directory: changes": OUs for new accounts (empty — creation is unavailable; built-in containers
  are not allowed), UPN suffixes, login template (`{f}.{last}` with transliteration by default: Ivan Ivanov →
  `i.ivanov`), "Creation only after approval" (on by default). Account profiles: department and position → OU,
  groups, attributes, UPN suffix.
- Preview without writing: DN, login, UPN, groups. The login and UPN are unique in the domain, the name in the OU;
  taken ones get the next number (`i.ivanov2`), without telling which ones are taken. Up to 30 previews a minute.
- Approval by a second person with the same permission in "Approvals": the approver sees the employee, the approved
  names are kept (a change before writing goes to the audit log and the ticket). If there is no one to approve, the
  request is refused at once. Without approval superadmins are notified.
- Step-by-step write: a disabled account is created, the password is set over LDAPS, the account is enabled with
  "change password at next sign-in", groups are added, the result is read back. A failure midway leaves "the account
  was created but is disabled", nothing is deleted; "Retry" (the requester or a directory administrator) continues
  only with the account this operation created (`objectGUID`) and only while it has not been used; the password is
  set once. Two running operations cannot take the same name. The temporary password is shown once to the requester,
  after success.
- Linking to an employee requires the permission to edit the directory and a matching full name; one unfinished
  creation per employee. If the account cannot be read back at once, the next sync links it.
- After creation the account is in the portal directory, linked to the employee, and the checklist item is done. In
  the "New employee" template the "AD account" item (enable) is replaced with "Create the AD account".
- Hard bans: built-in containers (now also for operations on existing accounts and groups), accounts with
  `adminCount = 1`, privileged groups by SID, `adminCount = 1`, groups nested in privileged ones and groups whose
  `objectSid` cannot be read — including for the "Add to group" operation. Invisible formatting characters (text
  direction overrides and the like) are not allowed in names.
- No mailbox is created — only the UPN.

**AD groups** (ADR-0007, stage 3)

- Operations `group.create`, `group.update` (description and owner) and `group.delete`, permission
  `directory.group.manage` (superadmin by default). New "AD groups" page: groups from the directory mirror, a group
  card with members (search, pages), "Add member" and "Remove". Only groups of the area (group OUs and allowed
  groups): others are neither shown nor read (403); membership of privileged groups is neither shown nor stored.
  The list re-reads AD by itself when the mirror is empty or older than 10 minutes, "Refresh from AD" needs the right
  to manage groups and runs at most every 30 seconds; a group with members is read at most once a minute.
- "Settings → Active Directory: changes → AD groups": group OUs (empty — group operations are unavailable; built-in
  containers are not allowed; any group in these OUs is allowed for adding and removing members — keep only Pult
  groups there) and "Group creation requires approval" (off by default; it also covers owner changes).
- Creation: security or distribution group, global or domain local; name up to 64 characters, `sAMAccountName` up to
  256, both unique in the domain, no invisible characters; the owner is a non-privileged account or group from the
  directory (checked on request and before writing). A retry after a failure continues with the same group
  (`objectGUID`, or by DN, `sAMAccountName` and type if it was not saved) and creates no second one; after writing,
  the mirror is updated at once. A second delivery of the job leaves a running operation alone for 5 minutes; an
  interrupted deletion is closed by `objectGUID`.
- Deletion: only an empty group that is not the primary group (`primaryGroupID`) of any account and is not
  referenced by access resources, account profiles, settings or pending membership operations (refused with the
  list of references; emptiness is checked against the mirror); always after
  approval by a second person; the full group description goes to the audit log. Changes are audited with
  before/after. If there is no one to approve, the request is refused with a clear message.
- "Access resources": an "AD group" resource can be created together with a new group — the resource is inactive
  and turns on by itself once the group is created; the state is shown in the list, a failed one has "Retry"; if
  rejected, the resource can be turned on manually.
- Privileged groups (by SID, `adminCount = 1`, nested) are never changed or deleted, and their membership is never
  changed — now also for "Remove from group".
- New mirror table of groups and their members; migration `20261207000000_directory_groups`. The write account needs
  rights on the group OUs — see `docs/directory.md`.

**Moving and offboarding in AD** (ADR-0007, stage 4)

- "Move" (`directory.user.move`): the account is moved by `objectGUID` to another allowed OU with the same name;
  both OUs are checked, a taken name in the target OU is a clear refusal with no suffixes; a retry does not move it
  twice. The audit log has the DN before/after, and the directory gets the new DN at once.
- "Offboard" (`directory.user.offboard`) — always after approval by a second person (not the requester and not the
  person leaving): disable, remove from the groups in the write scope (the list "before" is saved), description
  "Left DD.MM.YYYY, ticket #N", move to the archive OU. Progress is recorded; a failure midway says what was done,
  and "Retry" checks the facts in AD (re-enabled — disables again, added to a group in scope — removes it) and does
  not write what is already done. A privileged group in scope does not stop offboarding — the report says "remove
  manually". An approval older than 7 days or an account moved after approval needs a new approval; a second request
  for the same account is refused. After success the employee is archived in the directory, Pult sign-in is closed,
  access granted through Pult is revoked, and a report of what was granted (groups, access, printers) goes to the
  ticket and to the manager (without ticket numbers and groups outside the scope).
- Without the move or offboard permission the request is refused before AD is contacted, the same way for any
  account. A ticket number in an operation requires the permission to work with tickets.
- Setting "Archive OU for former employees": empty means no offboarding; not a built-in container and must not
  overlap the user OUs or the creation OUs. Accounts in it are view-only; only offboarding moves accounts there, and
  moving them back needs the separate `directory.user.restore` permission. Pult does not delete accounts — a domain
  administrator does.
- "Move" and "Offboard" buttons are in the ticket card and the employee card; in the "Employee leaving" template
  the "Disable the AD account" item is replaced with "Offboard in AD". Scenario steps `ad.move` and `ad.offboard`;
  the "Robot" role does not get these permissions by default. Privileged and service accounts are never moved or
  offboarded.
- Migration `20261209000000_directory_offboard`. To move accounts the write account needs to delete objects in the
  source OU and create them in the target OU — see `docs/directory.md`.

**Reverting operations and the "AD changes" report** (ADR-0007, stage 5)

- **"Revert"** on a directory operation (ticket card, group page, report) requests a reverse operation with the
  basis "Revert of operation #N" and the same checks as a normal request: permission for the reverse kind, scope,
  service and privileged accounts, approval. Reversible: group membership, enable and disable, card attributes and
  flags (the "before" values), move (back), group change, group creation (deleting the empty group, with approval),
  account creation (by disabling). Password resets, unlocks and group deletions cannot be reverted — there is no
  button and the response gives the reason.
- **Reinstating an offboarded user** reverts offboarding (`user.reinstate`, `directory.user.restore` permission):
  back from the archive OU, the "before" description and groups, enabling as the last step. A partial offboarding
  reverts only what was done. Access revoked at offboarding and groups of "Access request" resources are not
  restored — they have to be requested again.
  Reverting a reinstatement is a new offboarding with approval.
- If the object was changed outside Pult, the differences "after the operation / now in AD" are shown and the revert
  runs only after confirmation. An operation cannot be reverted twice; reverting a revert is a normal operation.
  Operations now have a number.
- **"AD changes" report** ("Reports", `directory.report` or `directory.manage` permission): operations for a period
  filtered by requester, kind, OU and ticket; totals — done, "already so", failed, awaiting approval, rejected; CSV
  export up to 10,000 rows with formula protection, exports are audited.
- Migration `20261211000000_directory_revert`.

### 中文

启用 AD 帐户或重置密码时，会检查嵌套组和主要组。如果无法确认主要组，操作会被拒绝。已更新 serde_json 和 pin-project-lite。

**人事事件来源**（ADR-0008，R5 阶段）

- **“人事事件”**（权限 `helpdesk.hr.events` 和 `helpdesk.hr.manage`，默认关闭）：入职、离职和调岗通过 API 从人事系统传入，
  或来自 CSV 文件，并成为带预置场景的工单。未经审批，机器人不会更改任何内容；没有来源时，一切照旧。
- 人事系统密钥只能提交事件：有有效期、可吊销并限制频率。API 令牌仍为只读。来源不能选择场景、组或 OU，其指定的主管也不能代替第二位工程师。
- 重复的事件不会创建第二个工单。员工按工号而非姓名查找；存疑情况、服务账户、特权账户和超级管理员由人工处理。
- 事件超过每日上限时，工单等待管理员确认。取消或改期会停止尚未进行任何更改的场景；如更改已开始，则在工单中记录并发送通知，不会回滚。
- CSV：UTF-8 和 Windows-1251，应用前逐行检查错误。
- 迁移 `20261214000000_hr_events.sql`。详见 `docs/hr-events.md`。

**修复：通过 Pult 停用和启用账户**

- 通过 Pult 停用账户（或打开卡片时状态被刷新）后，员工仍留在通讯录中；点击“启用”后其用户可能仍处于停用状态。
  现在下一次同步会将员工归档并关闭会话，启用后则恢复。由人工归档的员工不受影响。
- 迁移 `20261213000000_ad_applied_state.sql` 本身不会归档任何人。更新前通过 Pult 停用但仍留在通讯录中的员工，请手动归档。

**AD 事件触发器与访问权限核对**（ADR-0008，R4 阶段）

- **“AD 事件”**（权限 `directory.manage`，默认全部关闭）：账户已过期、长期未登录、在 AD 中被手动停用但访问权限仍在。
  事件要么记入报告，要么创建带场景的工单，由机器人等待审批；不会静默更改任何内容。
  如果等待期间账户被延期或重新启用，场景会终止：每次更改前都会重新从 AD 读取账户。
- 一个事实对应一个事件。启用触发器时记录基线，不处理不完整的同步，超过每日上限时只发一条警告而不创建工单。
  Pult 自身的更改、服务账户和特权账户不算事件。
- **“与 AD 核对访问权限”**——资源负责人可看到谁通过 AD 组拥有访问权限，但并非通过 Pult 授予。只读取 AD。
- “收回访问权限”步骤新增“全部已授予的访问权限”：审批人可看到清单，之后授予的权限予以保留。新增两个供触发器使用的内置场景，默认停用。
- 迁移 `20261212000000_ad_triggers.sql`；更新后会执行一次完整的 AD 同步。详见 `docs/directory.md`。
- 修复：中断后由重试完成的账户移动，现在在报告中显示为已完成，并且可以撤销。

**预置机器人场景**（ADR-0008，阶段 R3）

- **以停用状态提供**，连同其服务目录类别（同样停用），文本使用安装语言：“员工入职”“员工离职”“员工调岗”“临时员工或
  承包商”。启用方法：检查步骤，保存场景（自动运行将以您的名义执行），然后启用场景及其类别。列表中显示“预置”标记；
  “复制”会创建步骤相同的自有场景。
- **新步骤：**“更新账户信息”（部门——明确指定或取自配置文件、职位、办公室、主管——通过 `user.update`，空值不写入）、“更换配置文件”（原配置
  文件的组 → 新配置文件的组）、“办公室打印机”（组资源通过访问请求，其余通过检查项）。“授予访问权限”增加期限，
  “账户有效期”增加天数偏移。
- **“新账户”**——步骤员工的来源：同一次运行中先前创建的账户。
- **步骤条件**——表单字段：未填写时跳过该步骤。
- 审批主管可以来自“员工”表单字段；此类审批不会放行目标来自表单的 AD 步骤——这些步骤仍需第二位工程师审批。
- “员工调岗”还会按新配置文件更新部门（`department`）。如果通讯录中已是新部门，更换配置文件会以明确的错误停止
  （或在表单中填写原部门）。更换配置文件的“继续”会补完首次执行的操作列表，不会重复。
- 审批人能看到审批的内容：文本中包含姓名、配置文件、职位和办公室；预览中显示配置文件及其组。
- 除解锁外，任何操作都不会修改 Pult 自身的服务账户（读取和写入）；按域设置中的 DN、UPN 或登录名识别。
- 预置场景需要为“机器人”角色授予 `directory.user.edit`、`.flags`、`.create`、`.enable`、`.offboard`——不会自动授予。
- 迁移 `20261210000000_typical_scenarios.sql`。详见 `docs/scenarios.md`。

**执行机器人场景**（ADR-0008，阶段 R2）

- **“机器人场景”**（权限 `helpdesk.scenario.manage`，默认超级管理员）：无需代码的步骤——按配置文件创建 AD 账户、
  启用、禁用、有效期、属性、组、授予和收回访问、审批（主管、资源负责人、第二位工程师）、检查清单事项、通知、
  等待日期、按资产清单检查电脑、解决工单。参数来自工单字段、服务目录表单字段（新增字段类型“日期”和“员工”）或
  常量，保存时检查类型。修改步骤生成新版本，已开始的运行沿用原版本。按工单编号预览不写入任何内容。
- **启动：**从工单卡片（权限 `helpdesk.scenario.run`——工程师、超级管理员）、通过模板、服务目录表单（“创建工单时
  运行的场景”）以及规则动作“运行场景”。
- **机器人代表某人执行**（启动者、版本作者或点击“继续”的人），权限为“机器人”角色与此人权限的交集。组以外的 AD
  操作需为“机器人”角色添加相应的 `directory.*` 权限；预览会提示缺少的权限。
- **执行：**每个步骤是独立的队列任务并有自己的键，重复投递不会重复执行；等待不占用任务。出错时场景停止并显示已完成
  和未完成的内容——“继续”从停止处继续，或“取消场景”。“停止机器人”同样冻结场景；每小时限额与访问授予共用。
  超过“批量步骤阈值”（默认 10 个对象）的步骤需等待第二位工程师审批。
- 新账户的**临时密码**在事项未完成时仅向“交付电脑和密码”事项的执行人显示一次；机器人创建的账户密码保留 14 天。
  不会进入动态或邮件。
- **防范申请人：**员工取自表单或工单的 AD 或访问步骤，之前必须有“审批”步骤（为申请人本人授予访问除外）；收件人和
  审批人只能是固定值；访问始终由资源负责人审批，批准后机器人立即授予；任何人都不能通过机器人修改自己的账户；申请人、
  启动者和步骤涉及的员工不能审批。批量阈值按整个运行计算，每小时限额按操作计算。自动启动每个工单只发生一次；规则只能
  在创建时启动场景。
- 动态和操作中的 AD 错误不再显示目录内部细节。
- 迁移 `20261208000000_scenarios.sql`。详见 `docs/scenarios.md`。

**执行机器人：授予和收回访问**（ADR-0008，阶段 R1）

- **访问资源类型：** AD 组、打印机（`PRN-…` 组）、共享文件夹（路径和组）、应用程序（组和名称——“我的访问权限”中显示
  电脑上是否已安装）、外部系统（向扩展发送 Webhook，通过 API 回复）、手动（检查项）。带 AD 组的“其他”类型改为
  “共享文件夹”（仍通过同一组授予），无组的改为“手动”。
- **机器人**以自身身份授予已审批的访问：系统角色“机器人”仅有 `directory.group.add_member` 和
  `directory.group.remove_member`，权限和 AD 范围检查与人工相同。审计记录机器人、资源、请求和审批人。
- **“设置 → 执行机器人”：** “审批后由机器人授予访问”（默认关闭）、“停止机器人”、每小时步骤限额、最近操作。
  工单中新增“交给机器人”。
- **“收回访问”**——员工在“我的访问权限”中、资源负责人在“审批”中操作。显示已授予 / 已收回 / 错误状态及授予历史。
- **临时访问：** 在工单中或审批时设置“访问截止”；提前一天提醒员工和负责人，到期由机器人自动收回。
- **打印机：** “打印机 / 多功能一体机”类型新增 MAC、打印队列和 AD 组字段。“设置 → 打印机和组”：建议的队列和
  `PRN-…` 组、AD 核对、CSV 导出。`deploy/ad/new-printer-groups.ps1` 创建缺少的组（默认仅预览）。检查项“连接办公室打印机”。
- **从 CSV 导入文件夹**，带预览和 AD 组核对；`deploy/ad/export-gpp-shortcuts.ps1` 从 GPO 导出文件夹快捷方式（只读）。
- **可靠的授予与收回：**
  - 按授予时的方式收回（授予时记录组、类型和扩展）：修改资源不会影响收回。
  - 如果同一组已通过该员工的另一个有效请求授予（续期、共用一个组的打印机和文件夹），收回时只关闭请求、不更改 AD，
    工单动态中显示由哪个工单保留该组。
  - 授予前机器人检查请求已审批、工单未关闭、资源已启用；机器人不会重新打开已关闭的工单，访问步骤的检查项在已关闭
    工单中也可勾选。
  - 扩展须在 72 小时内回复 Webhook（逾期返回 `410`），否则步骤失败。访问 Webhook 在签名正文中包含 `sent_at`，
    并带有 `X-Pult-Timestamp` 头。
  - 失败的步骤可“重试”（工程师、资源负责人或资源管理员）；卡住的步骤可“重置步骤”（资源管理员）。到期收回失败会自动
    重试（最多三次，每小时最多一次），并通知资源负责人和资源管理员。
  - 申请人只看到概括的错误原因，完整文本仅工程师、负责人和资源管理员可见。
  - 负责人清除请求中的日期即可无限期批准。员工每小时最多收回自己的 20 项访问。机器人设置表单不会启动已停止的
    机器人——请使用“启动机器人”。
- 资源组必须列在“AD 目录：写入 → 允许将账户添加到的组”中；使用其他组的资源可以保存，但会显示警告。

**代理清单中的电脑打印机和网络快捷方式**（ADR-0008，阶段 R1；代理只读取）

- Windows 代理随硬件信息一起报告电脑打印机（名称、端口或 TCP/IP 端口地址、驱动程序、是否从打印服务器
  `\\服务器\队列` 连接、是否默认、共享及共享名），以及桌面（公共桌面和已登录用户桌面）上的 `.lnk` 网络快捷方式
  和已登录用户的网络驱动器。仅读取注册表和文件，不以用户身份启动进程。桌面仅取自 `HKLM` 中的本地配置文件夹
  （不能是链接）；重定向到服务器的桌面不读取。无法确定名称的用户被跳过。最多 500 台打印机，每个用户最多 100 个
  快捷方式和驱动器，总计最多 500 个。
- 电脑卡片：“打印机”和“网络快捷方式和驱动器”。旧版本代理不发送这些信息，显示“无数据”。
- “我的访问权限”、审批和工单中的访问请求显示员工电脑上是否已连接该打印机（资源队列或资产中的打印机地址：IP 或
  主机名），以及是否有指向该文件夹、其内部或其上级文件夹的快捷方式或驱动器：“是”“否”或“无数据”。这些仅是标记：
  连接和快捷方式由用户自己创建，不会据此授予或收回访问权限。
- 检查项“连接办公室打印机”显示员工电脑上已有哪些办公室打印机。
- “设置 → 打印机和组”：与打印服务器队列比对（安装代理并有共享打印机的电脑）——队列存在、没有队列、队列 IP 不同、
  按 IP 找到但名称不同；资产中没有对应打印机的队列单独列出，并附 `PRN-…` 组（“在 AD 中检查”显示该组是否存在）。

**创建 AD 账户**（ADR-0007，第 2 阶段）

- 操作 `user.create`，权限 `directory.user.create`（默认授予超级管理员；从不授予“机器人”角色）。“创建 AD 账户”按钮
  位于没有账户的通讯录员工卡片中，以及“新员工”模板中新的“创建 AD 账户”检查项上。
- “设置 → Active Directory：更改”：用于创建账户的 OU（留空则无法创建；不允许内置容器）、UPN 后缀、登录名模板
  （默认 `{f}.{last}` 并进行音译：Иван Иванов → `i.ivanov`）、“创建前须经审批”（默认开启）。账户配置文件：
  部门和职位 → OU、组、属性、UPN 后缀。
- 不写入的预览：DN、登录名、UPN、组。登录名和 UPN 在整个域内唯一，名称在 OU 内唯一；已被占用时使用下一个编号
  （`i.ivanov2`），但不说明哪些已被占用。每分钟最多 30 次预览。
- 由拥有相同权限的另一人在“审批”中审批：审批人可以看到员工，已审批的名称会被记录（写入前如有变更，记入审计日志
  和工单）。无人可审批时请求会被立即拒绝。无需审批时通知超级管理员。
- 分步写入：创建禁用账户、通过 LDAPS 设置密码、启用并要求“下次登录时更改密码”、添加组、回读结果。中途失败时
  显示“账户已创建但处于禁用状态”，不会删除任何内容；“重试”（请求者或目录管理员）仅针对本操作创建的账户
  （`objectGUID`）且仅在该账户尚未被使用时继续；密码只设置一次。两个正在执行的操作不会占用同一名称。临时密码在
  成功后仅向请求者显示一次。
- 与员工关联需要编辑通讯录的权限且全名一致；每名员工只能有一个未完成的创建。如果无法立即读取账户，下次同步时
  关联。
- 创建后账户出现在门户目录中，与员工关联，检查项标记为完成。“新员工”模板中的“AD 账户”（启用）检查项被替换为
  “创建 AD 账户”。
- 硬性禁止：内置容器（现在也适用于对现有账户和组的操作）、`adminCount = 1` 的账户、按 SID 或 `adminCount = 1`
  识别的特权组、嵌套在特权组中的组以及无法读取 `objectSid` 的组——包括“添加到组”操作。姓名中不允许不可见的格式
  字符（文本方向控制等）。
- 不创建邮箱——仅设置 UPN。

**AD 组**（ADR-0007，第 3 阶段）

- 操作 `group.create`、`group.update`（描述和所有者）和 `group.delete`，权限 `directory.group.manage`（默认授予
  超级管理员）。新增“AD 组”页面：来自目录镜像的组、带成员列表（搜索、分页）的组卡片、“添加成员”和“移除”；
  仅显示范围内的组（组 OU 和允许的组）：其他组不显示也不读取（403）；特权组的成员不显示也不存储。镜像为空或超过
  10 分钟时列表自动从 AD 重新读取，“从 AD 刷新”需要组管理权限且每 30 秒最多一次；带成员的组每分钟最多读取一次。
- “设置 → Active Directory：更改 → AD 组”：组 OU（留空则组操作不可用；不允许内置容器；这些 OU 中的组允许添加和
  移除成员——此处只放 Pult 管理的组）以及“创建组前须经审批”（默认关闭；也适用于所有者变更）。
- 创建：安全组或通讯组，全局或本地域；名称最多 64 个字符，`sAMAccountName` 最多 256 个字符，两者在域内唯一，
  不允许不可见字符；所有者为目录中的非特权账户或组（请求时和写入前检查）。失败后重试会继续使用同一个组
  （`objectGUID`；未保存时按 DN、`sAMAccountName` 和类型识别），不会创建第二个组；写入后立即更新镜像。任务重复
  投递时 5 分钟内不改动正在执行的操作；中断的删除按 `objectGUID` 结束。
- 删除：仅限空组，且该组不是任何账户的主要组（`primaryGroupID`），也未被访问资源、账户配置文件、设置或未完成的
  成员操作引用（拒绝时列出引用；空组状态与镜像核对）；始终需要第二人审批；审计日志中记录组的完整描述。修改会记录前后对比。无人可审批时给出明确拒绝。
- “访问资源”：可以在创建“AD 组”资源的同时创建新组——资源处于停用状态，组创建后自动启用；状态显示在列表中，失败时
  可“重试”；被拒绝时可手动启用资源。
- 特权组（按 SID、`adminCount = 1`、嵌套）从不被修改或删除，其成员也不会被修改——现在“从组中移除”也适用。
- 新增组及其成员的镜像表；迁移 `20261207000000_directory_groups`。写入账户需要组 OU 上的权限——参见
  `docs/directory.md`。

**AD 中的移动与离职**（ADR-0007，第 4 阶段）

- “移动”（`directory.user.move`）：按 `objectGUID` 将账户以相同名称移至另一个允许的 OU；两个 OU 都会检查，目标
  OU 中名称已被占用时明确拒绝、不加后缀；重试不会重复移动。审计日志记录 DN 前后对比，通讯录立即更新为新 DN。
- “离职”（`directory.user.offboard`）——始终需要第二人审批（不能是申请人或离职者本人）：停用、移出写入范围内的组
  （保存“之前”的列表）、描述“已离职 DD.MM.YYYY，工单 #N”、移至存档 OU。进度会记录；中途失败时说明已完成的部分，
  “重试”会核对 AD 中的实际状态（被重新启用则再次停用，被加入范围内的组则移除），已完成的不会重复写入。范围内的
  特权组不会中止离职——报告中提示“请手动移除”。审批超过 7 天或审批后账户被移动则需要重新审批；同一账户的第二个
  申请会被拒绝。成功后员工在通讯录中归档、Pult 登录关闭、通过 Pult 授予的访问权限被收回；授予情况报告（组、访问
  权限、打印机）发送到工单和直属上级（发给上级的不含工单编号和范围外的组）。
- 没有移动或离职权限时，在访问 AD 之前即拒绝，对任何账户都相同。操作中指定工单编号需要处理工单的权限。
- 设置“离职员工存档 OU”：留空则无法离职；不能是内置容器，不得与用户 OU 和创建用 OU 重叠。其中的账户仅可查看；
  只有离职会将账户移入，移回需要单独的 `directory.user.restore` 权限。Pult 不删除账户——由域管理员删除。
- “移动”和“离职”按钮位于工单卡片和员工卡片中；“员工离职”模板中的“停用 AD 账户”项替换为“在 AD 中办理离职”。
  场景步骤 `ad.move` 和 `ad.offboard`；“机器人”角色默认不授予这些权限。特权账户和服务账户从不移动或离职。
- 迁移 `20261209000000_directory_offboard`。移动账户时写入账户需要在源 OU 中删除对象、在目标 OU 中创建对象——参见
  `docs/directory.md`。

**撤销操作与“AD 变更”报表**（ADR-0007，第 5 阶段）

- 目录操作上的 **“撤销”**（工单卡片、组页面、报表）会请求一个反向操作，依据为“撤销操作 #N”，检查与普通请求相同：
  反向类型的权限、范围、服务和特权账户、审批。可撤销：组成员增减、启用与禁用、账户卡片和标志（恢复“之前”的值）、
  移动（移回）、组修改、创建组（删除空组，需审批）、创建账户（通过禁用）。重置密码、解锁和删除组无法撤销——没有
  按钮，响应中说明原因。
- **恢复离职用户**即撤销离职（`user.reinstate`，权限 `directory.user.restore`）：从存档 OU 移回，恢复之前的描述和组，
  最后一步启用账户。部分完成的离职只恢复已完成的部分。离职时收回的访问权限以及“访问申请”资源的组不会恢复——需要重新申请。撤销恢复即为
  需要审批的新离职。
- 如果对象在 Pult 之外被修改，会显示“操作之后 / AD 当前”的差异，确认后才执行撤销。同一操作不能撤销两次；撤销
  “撤销”是普通操作。操作现在有编号。
- **“AD 变更”报表**（“报表”，权限 `directory.report` 或 `directory.manage`）：按期间列出操作，可按请求人、类型、
  OU 和工单筛选；合计——已完成、“原本如此”、失败、等待审批、已拒绝；CSV 导出最多 10,000 行并防止公式注入，导出
  记入审计。
- 迁移 `20261211000000_directory_revert`。

## 0.3.2 — объекты AD из заявки и исправления аудита · AD objects from a ticket and audit fixes · 工单中的 AD 对象操作与审计修复

### Русский

**Active Directory: новые операции из заявки** (ADR-0007, этап 1)

- **«Убрать из группы»** — из разрешённых групп. Группы для добавления и исключения теперь выбираются из списка, а
  не вводятся DN. Разрешение `directory.group.remove_member`.
- **«Изменить карточку в AD».**
  - Правятся атрибуты, отмеченные в «Active Directory: изменения → Атрибуты, которые можно править»: ФИО,
    инициалы, должность, отдел, организация, телефоны, кабинет, описание, руководитель.
  - В окне — текущие значения из AD; записываются только изменённые поля.
  - Логин, почта, группы и атрибуты безопасности через Pult не правятся.
  - Разрешение `directory.user.edit`.
- **«Флаги учётки»:** пароль не истекает, сменить пароль при входе, последний день действия учётки. Разрешение
  `directory.user.flags`. В карточке учётки видны «Пароль не истекает» и «Действует до».
- Новые разрешения по умолчанию только у суперадминистратора. Учётке записи нужны права на запись выбранных
  атрибутов и `accountExpires` (таблица — в `docs/directory.md`).
- Решения: ADR-0007 (жизненный цикл объектов AD) и ADR-0008 (робот исполнения, выдача папок и принтеров через
  группы AD и групповые политики).

**Исправления и безопасность** (аудит)

- Состав группы в AD сравнивается по DN без учёта регистра (в том числе кириллицы) и пробелов — так же, как
  область записи. Операция, исчерпавшая попытки из-за недоступности контроллеров, завершается ошибкой, а не
  висит в очереди. Без прочитанного `userAccountControl` флаги учётки не записываются. Срок учётки без даты
  отклоняется.
- Пересланное сообщение нельзя править. Не больше двух одновременных загрузок на пользователя (заявки и чат
  вместе) и восьми одновременных скачиваний вложений заявок. Аватар больше 1024 точек по стороне отклоняется
  до декодирования.
- Слияние карточки справочника с учёткой AD переносит все ссылки (заявки, активы, доступы, согласования).
- Решение массовой заявки не закрывает дочерние в обход их проверок; массовую заявку нельзя слить как дубль,
  а при слиянии снимаются согласования дубля. Вебхук расширения всегда требует права на работу с заявками.
- После входа другого пользователя в той же вкладке сбрасываются кэш и черновики. Не больше 12 вкладок с
  живыми обновлениями и 20 push-подписок на пользователя. Поиск не считает `%` и `_` шаблоном.

**Обновление**

- Миграция `20261202000000_directory_lifecycle` добавляет новые операции и поле параметров операции.
- Миграция `20261203000000_audit_indexes` добавляет индексы для очистки и поиска.

### English

**Active Directory: new operations from a ticket** (ADR-0007, step 1)

- **Remove from group** — from allowed groups. Groups to add to or remove from are now picked from a list instead
  of typing a DN. Permission `directory.group.remove_member`.
- **Edit AD account details.**
  - You can edit the attributes ticked in "Active Directory: changes → Attributes that can be edited": name,
    initials, job title, department, company, phones, office, description, manager.
  - The dialog shows the current values from AD; only changed fields are written.
  - Logon name, e-mail, groups and security attributes are never edited through Pult.
  - Permission `directory.user.edit`.
- **Account flags:** password never expires, change password at next logon, last day the account is valid.
  Permission `directory.user.flags`. The account card shows "Password never expires" and "Valid until".
- The new permissions belong only to the superadministrator by default. The writer account needs write permission
  on the selected attributes and on `accountExpires` (see the table in `docs/directory.md`).
- Decisions: ADR-0007 (AD object lifecycle) and ADR-0008 (execution robot, granting folders and printers through
  AD groups and Group Policy).

**Fixes and security** (audit)

- AD group membership compares DNs ignoring case (including Cyrillic) and spaces, the same way as the write
  scope. An operation that ran out of attempts because the domain controllers were unreachable now fails instead
  of staying queued. Account flags are not written if `userAccountControl` could not be read. An account expiry
  without a date is rejected.
- A forwarded message cannot be edited. At most two concurrent uploads per user (tickets and chat together) and
  eight concurrent ticket attachment downloads. An avatar larger than 1024 pixels per side is rejected before
  decoding.
- Merging a directory card with an AD account moves all references (tickets, assets, access, approvals).
- Resolving a major ticket no longer closes children past their checks; a major ticket cannot be merged as a
  duplicate, and merging withdraws the duplicate's approvals. An extension webhook always requires the ticket
  work permission.
- When another user signs in in the same tab, the cache and drafts are cleared. At most 12 live-update tabs and
  20 push subscriptions per user. Search no longer treats `%` and `_` as wildcards.

**Upgrade**

- Migration `20261202000000_directory_lifecycle` adds the new operations and an operation parameters field.
- Migration `20261203000000_audit_indexes` adds indexes for cleanup and lookups.

### 中文

**Active Directory：工单中的新操作**（ADR-0007，第 1 步）

- **移出组**：从允许的组中移出。添加或移出的组现在从列表中选择，无需输入 DN。权限 `directory.group.remove_member`。
- **编辑 AD 账户信息**：
  - 可编辑在“Active Directory：更改 → 可编辑的属性”中勾选的属性：姓名、缩写、职务、部门、公司、电话、办公室、描述、经理；
  - 对话框显示 AD 中的当前值，只写入修改过的字段；
  - 登录名、邮箱、组和安全属性不会通过 Pult 修改；
  - 权限 `directory.user.edit`。
- **账户标志**：密码永不过期、下次登录时更改密码、账户有效的最后一天。权限 `directory.user.flags`。账户卡片显示“密码永不过期”和“有效期至”。
- 新权限默认只授予超级管理员。写入账户需要对所选属性和 `accountExpires` 的写入权限（见 `docs/directory.md` 中的表格）。
- 决策：ADR-0007（AD 对象生命周期）和 ADR-0008（执行机器人，通过 AD 组和组策略分配文件夹和打印机）。

**修复与安全**（审计）

- AD 组成员关系按 DN 比较，忽略大小写（包括西里尔字母）和空格，与写入范围一致。因域控制器不可达而用尽重试的操作现在以失败结束，而不是一直排队。若未能读取 `userAccountControl`，不会写入账户标志。没有日期的账户过期设置会被拒绝。
- 转发的消息不能编辑。每个用户最多同时上传两个文件（工单和聊天合计），工单附件最多同时下载八个。单边超过 1024 像素的头像在解码前即被拒绝。
- 将目录卡片与 AD 账户合并时会迁移所有引用（工单、资产、访问权限、审批）。
- 解决重大工单不再绕过子工单的检查将其关闭；重大工单不能作为重复工单合并，合并时会撤回重复工单的审批。扩展的 Webhook 始终需要处理工单的权限。
- 同一标签页中其他用户登录时，会清除缓存和草稿。每个用户最多 12 个实时更新标签页和 20 个推送订阅。搜索不再将 `%` 和 `_` 视为通配符。

**升级**

- 迁移 `20261202000000_directory_lifecycle` 添加新操作和操作参数字段。
- 迁移 `20261203000000_audit_indexes` 添加用于清理和查找的索引。

## 0.3.1 — избранные GIF из KLIPY вместо «Мои GIF» · favorite KLIPY GIFs instead of "My GIFs" · 用 KLIPY 收藏 GIF 取代“我的 GIF”

### Русский

**GIF в сообщениях**

- Подборка загруженных GIF «Мои GIF» убрана: вместо неё вкладка «Избранное» с GIF из KLIPY. Звёздочка в углу GIF
  во вкладке поиска добавляет его в избранное, звёздочка в «Избранном» — убирает; GIF из переписки добавляется
  через «…» → «В избранное». Новые — сверху, до 200 GIF на сотрудника. Нажатие сразу отправляет GIF в чат.
- Избранное видит и меняет только его владелец. Портал хранит лишь ссылки на анимации KLIPY (зашифрованными,
  как текст сообщений) и принимает только ссылки на серверы KLIPY; сами анимации браузер берёт у KLIPY.
- Вкладка поиска KLIPY называется «GIF»; подсказка «Search KLIPY» и подпись «Powered by KLIPY» остаются.
- Пока поиск KLIPY выключен, в панели только эмодзи, без нижних вкладок; избранное сохраняется до его включения.
- Избранное меняется не чаще 60 раз в минуту на сотрудника.

**Обновление**

- Миграция `20261201000000_chat_klipy_favorites` удаляет таблицу «Мои GIF» вместе с загруженными в неё файлами и
  создаёт таблицу избранного. GIF, уже отправленные в переписку, остаются вложениями сообщений.
- Адреса API `/api/chat/gifs…` и `/api/chat/{id}/gifs/{gif}` убраны; добавлены `GET`/`PUT /api/chat/klipy/favorites`
  и `DELETE /api/chat/klipy/favorites/{slug}`.

### English

**GIFs in messages**

- The "My GIFs" collection of uploaded GIFs is removed. It is replaced by a "Favorites" tab with KLIPY GIFs. The star in
  the corner of a GIF in the search tab adds it to favorites; the star in "Favorites" removes it; a GIF from a chat
  is added via "…" → "Add to favorites". The newest come first, up to 200 GIFs per employee. A tap sends the GIF.
- Only the owner sees and changes their favorites. The portal keeps only links to KLIPY animations (encrypted, like
  message text) and accepts only links to KLIPY servers; the browser loads the animations from KLIPY.
- The KLIPY search tab is now called "GIF"; the "Search KLIPY" hint and the "Powered by KLIPY" credit stay.
- While KLIPY search is off, the panel shows only emoji with no bottom tabs; favorites are kept until it is on again.
- Favorites change at most 60 times a minute per employee.

**Upgrade**

- Migration `20261201000000_chat_klipy_favorites` drops the "My GIFs" table with the files uploaded to it and creates
  the favorites table. GIFs already sent to chats stay as message attachments.
- The `/api/chat/gifs…` and `/api/chat/{id}/gifs/{gif}` API paths are removed; `GET`/`PUT /api/chat/klipy/favorites`
  and `DELETE /api/chat/klipy/favorites/{slug}` are added.

### 中文

**消息中的 GIF**

- 移除了上传 GIF 的“我的 GIF”合集，改为收录 KLIPY GIF 的“收藏”标签。在搜索标签中点击 GIF 角落的星标即可收藏，
  在“收藏”中点击星标即可移除；聊天中的 GIF 可通过“…”→“加入收藏”添加。最新的排在最前，每位员工最多 200 个。
  点击即可发送 GIF。
- 收藏只有本人可见、可修改。门户只保存 KLIPY 动画的链接（与消息文本一样加密），且只接受指向 KLIPY 服务器的链接；
  动画由浏览器直接从 KLIPY 加载。
- KLIPY 搜索标签改名为“GIF”；“Search KLIPY”提示和“Powered by KLIPY”署名保留。
- KLIPY 搜索关闭时，面板只显示表情，没有底部标签；收藏会保留到重新开启。
- 每位员工每分钟最多修改收藏 60 次。

**升级**

- 迁移 `20261201000000_chat_klipy_favorites` 删除“我的 GIF”表及其中上传的文件，并创建收藏表。已发送到聊天中的
  GIF 仍作为消息附件保留。
- 移除了 API 路径 `/api/chat/gifs…` 和 `/api/chat/{id}/gifs/{gif}`；新增 `GET`/`PUT /api/chat/klipy/favorites`
  和 `DELETE /api/chat/klipy/favorites/{slug}`。

## 0.3.0 — люди и общение: профиль, стена, лента, мессенджер, GIF, база знаний · people and communication: profile, wall, feed, messenger, GIFs, knowledge base · 人与沟通：个人主页、留言墙、动态、即时消息、GIF、知识库

### Русский

**Присутствие и статус**

- Присутствие, как в мессенджерах: «В сети», «Отошёл», «Не беспокоить», «Не в сети». Открытая вкладка портала
  раз в минуту сообщает, что сотрудник на месте; через 10 минут без действий — «Отошёл». Режим выбирается в
  меню учётной записи: «Автоматически», «Отошёл», «Не беспокоить», «Невидимка» (коллеги видят «Не в сети»).
- «Не беспокоить» не отправляет уведомления на устройства: они остаются в колокольчике.
- Свой статус — значок и текст («В отпуске», «На совещании», «Работаю удалённо» или свой) со сроком: 30 минут,
  час, 4 часа, сегодня, неделя или без срока.

**Аватар, страница сотрудника, стена и лента**

- Аватар загружается в «Мой профиль» → «Профиль для коллег»: картинка обрезается в квадрат и сжимается в
  браузере; анимированный GIF до 15 МБ сервер обрезает в квадрат 256 точек с сохранением всех кадров (если и
  так больше 1 МБ — пропускает часть кадров и уменьшает сторону). Принимаются только JPEG, PNG, WebP и GIF,
  проверяется содержимое файла, а не расширение; прозрачная картинка ложится на белый фон.
- Страница сотрудника (`/people/<id>`): аватар, присутствие, статус, должность, отдел, площадка, контакты из
  справочника, «О себе» и кнопка «Написать». Аватары и присутствие — в справочнике, в меню учётной записи и
  в «Сообщениях».
- Стена на странице сотрудника: записи коллег, ответы, «Нравится». Владелец выбирает, кто пишет: все коллеги,
  только он сам (коллеги отвечают) или стена выключена. Владелец получает уведомление о новой записи, автор —
  об ответе; не больше 30 записей за 10 минут.
- «Лента» в меню: записи со стен всех коллег, новые сверху, с ответами и «Нравится»; новые записи появляются
  сами, свою можно опубликовать прямо из ленты. Выключенные стены в ленту не попадают.
- Новое право «Модерация профилей и стен» (по умолчанию — у суперадминистратора): убрать чужой аватар или
  запись. Действие попадает в журнал аудита.

**Сообщения**

- Оформление привычного мессенджера: фон с узором, цветные пузыри с «хвостиком», время в правом нижнем углу,
  разделители по дням, «Новые сообщения» при входе, цветные аватары и имена в группах, крупные эмодзи. Лента
  не прыгает, пока догружаются картинки и пока вы читаете старое (внизу — кнопка со счётчиком новых); на
  телефоне переписка открывается на весь экран.
- Ответ с цитатой, пересылка в другой чат (вместе с файлами), реакции, закреплённое сообщение, «печатает…»,
  ✓ — отправлено, ✓✓ — прочитано. Разметка: **жирный**, _курсив_, ~~зачёркнутый~~, `код` и блоки кода.
  Поле ввода растёт вместе с текстом, ↑ — правка последнего своего сообщения.
- Вложения: скрепка, вставка из буфера или перетаскивание на всю переписку; до 10 файлов в сообщении, те же
  типы и предел размера, что у вложений заявок (по умолчанию 25 МБ). Картинки — мозаикой прямо в переписке и
  во весь экран с листанием, остальные файлы скачиваются. Имя и содержимое файла хранятся зашифрованными
  ключом портала, как и текст; открыть вложение могут только участники чата (вышедший — только отправленные
  до выхода). Загруженный, но не отправленный файл удаляется через сутки.
- Поиск по переписке (последние 5000 сообщений) и все её файлы — фото сеткой и документы, с переходом к
  сообщению.
- Новая панель эмодзи: разделы, поиск по словам на русском и английском, недавние. Эмодзи одного вида на всех
  компьютерах, в том числе на Windows 10: набор Noto, на Mac и iPhone — родные Apple.
- GIF: личная подборка «Мои GIF» (до 200 GIF, до 10 МБ каждый) — загрузить с компьютера или сохранить из чата,
  отправить одним нажатием.
- Поиск GIF в KLIPY: суперадминистратор вводит ключ приложения KLIPY (бесплатно, Partner Panel на
  partner.klipy.com) в «Настройки» → «Сообщения», и в панели появляется вкладка «KLIPY» — популярное и поиск
  по библиотеке. По правилам KLIPY браузер обращается к KLIPY напрямую, портал анимации не хранит: в
  переписке остаётся зашифрованная ссылка, а если анимацию уберут у KLIPY — её подпись. Пока ключа нет, к
  KLIPY никто не обращается и политика CSP их адресов не пропускает.
- Список переписок: поиск, «Непрочитанные», время последнего сообщения, беззвучные чаты, число вложений или
  «GIF» вместо текста. Звук и уведомления на рабочем столе (настраиваются в браузере), непрочитанное — в
  заголовке вкладки.
- Суперадминистратор видит, сколько места занимают переписки, и задаёт срок хранения вложений (по умолчанию
  — всегда). Сообщения по-прежнему не удаляются никогда.

**База знаний**

- Статьи оформлены «как в Telegraph»: крупный заголовок, шрифт с засечками, картинки на всю ширину с подписью,
  содержание для длинных статей, время чтения, печать. Таблицы, зачёркнутый текст, списки задач.
- Вложения статей: файлы и картинки добавляются вставкой, перетаскиванием или скрепкой. Черновик из заявки
  забирает её открытые вложения.
- Новый редактор: панель оформления (заголовки, списки, цитата, код, ссылка, таблица), просмотр рядом с
  текстом, Ctrl+B/I/K/S, предупреждение о несохранённых изменениях. В списке статей — обложка и начало текста.

**Письма и интерфейс**

- Письма оформлены карточкой: название организации, номер заявки, цветная полоса по смыслу письма, текст в
  рамке, кнопки. Служебные письма администраторам — в том же оформлении.
- Живее главная, страница «404» и понятная страница ошибки вместо английского «Something went wrong!»,
  цветные значки в пустых списках.

**Безопасность и надёжность**

- Суточная квота вложений на сотрудника (1 ГБ) с проверкой под блокировкой; ограничено число одновременных
  скачиваний; загрузка вложений и аватара получает тот же долгий срок, что вложения заявок.
- Символы смены направления текста убираются из имён файлов, сообщений, статуса и записей.
- Подборка GIF ограничена по объёму и частоте пополнения, файл GIF проверяется по полной сигнатуре; GIF не
  уходит дважды, удаление — с подтверждением. Ссылка на GIF из KLIPY принимается только с серверов KLIPY и
  только из безопасных знаков; номер сотрудника для KLIPY обезличен; ключ не пишется в журнал аудита.
- Уменьшение GIF-аватара не обходит предел одновременной работы при оборванном запросе.

**Исправлено**

- Файл, загружающийся при переключении чата или во время правки, больше не теряется; во время отправки можно
  продолжать прикреплять файлы; файл, брошенный мимо поля, не открывается вместо портала; при вставке текста
  из Word не прикрепляется картинка.
- Меню «…» и «+» не обрезаются рамкой списка или переписки (у нижнего края открываются вверх); у поля ввода
  нет второй рамки при фокусе; выбор реакции не прячется за краем ленты; реакция на телефоне — из меню
  сообщения; поиск и файлы на телефоне закрываются после перехода к сообщению; кнопка «Назад», если чат не
  открылся.
- Меню профиля не уходит под карточку справочника; всплывающие сообщения видны поверх открытых окон.
- Смена статуса не сбрасывает его срок; справочник не мигает аватарами при поиске; ответы на стене
  ограничены для каждой записи, а не для всей страницы.
- Ошибки подборки GIF переведены на английский и китайский; «Мои GIF» не перекачиваются при каждом открытии.
- Сохранение срока хранения вложений не сбрасывает другие настройки «Сообщений».

**Обновление**

- Миграции только добавляют таблицы, столбцы и индексы, существующие данные не меняются: `20261127000000_profile` (профиль,
  аватары, стена), `20261127000001_chat_files` (вложения сообщений), `20261127000002_feed` (лента),
  `20261128000000_kb_messenger` (ответы, реакции, закрепление, вложения статей), `20261129000000_chat_gifs`
  («Мои GIF»), `20261130000000_chat_klipy` (GIF из KLIPY).
- Поиск KLIPY выключен, пока не введён ключ.

### English

**Presence and status**

- Messenger-style presence: Online, Away, Do not disturb, Offline. An open portal tab reports once a minute
  that the employee is around; after 10 minutes without input they show as Away. The mode is picked in the
  account menu: Automatic, Away, Do not disturb, Invisible (colleagues see Offline).
- Do not disturb stops notifications from going to devices: they stay in the bell.
- Custom status — an emoji and text ("On vacation", "In a meeting", "Working remotely" or your own) with an end
  time: 30 minutes, an hour, 4 hours, today, this week or none.

**Avatar, employee page, wall and feed**

- Upload an avatar in My profile → Profile for colleagues: the browser crops the picture to a square and
  shrinks it; the server crops an animated GIF of up to 15 MB to a 256-pixel square and keeps every frame (if it
  is still over 1 MB, it drops frames and reduces the size). Only JPEG, PNG, WebP and GIF are accepted, and the
  file content is checked, not the extension; a transparent picture gets a white background.
- Employee page (`/people/<id>`): avatar, presence, status, position, department, site, phonebook contacts,
  About, and a Message button. Avatars and presence appear in the phonebook, the account menu and Messages.
- A wall on the employee page: colleagues' posts, replies and likes. The owner chooses who can post: all
  colleagues, only the owner (colleagues reply) or nobody. The owner is notified about new posts, the author
  about replies; at most 30 posts per 10 minutes.
- Feed in the menu: posts from all colleagues' walls, newest first, with replies and likes; new posts appear on
  their own, and you can post right from the feed. Walls that are turned off are not in the feed.
- New permission "Moderate profiles and walls" (superadmin by default): remove someone's avatar or post. The
  action is recorded in the audit log.

**Messages**

- A familiar messenger look: a patterned background, colored bubbles with tails, the time in the bottom-right
  corner, day separators, a "New messages" marker on entry, colored avatars and names in groups, large emoji.
  The view does not jump while images load or while you read older messages (a button at the bottom counts new
  ones); on a phone the chat opens full screen.
- Reply with a quote, forward to another chat (with files), reactions, a pinned message, "typing…", ✓ sent and
  ✓✓ read. Formatting: **bold**, _italic_, ~~strikethrough~~, `code` and code blocks. The message box grows
  with the text, ↑ edits your last message.
- Attachments: the paperclip, pasting, or dropping anywhere on the chat; up to 10 files per message, the same
  types and size limit as ticket attachments (25 MB by default). Images show as a mosaic in the chat and full
  screen with browsing, other files download. File names and contents are stored encrypted with the portal key,
  like the text; only chat members can open an attachment (a former member, only those sent before they left).
  An uploaded file that is never sent is deleted after a day.
- Search in a chat (the last 5,000 messages) and all of its files — photos in a grid and documents, with a jump
  to the message.
- A new emoji panel: categories, search by Russian and English words, recently used. Emoji look the same on
  every computer, Windows 10 included: the Noto set, native Apple emoji on a Mac or iPhone.
- GIFs: a personal "My GIFs" collection (up to 200 GIFs, up to 10 MB each) — upload from your computer or save
  from a chat, send with one tap.
- GIF search with KLIPY: the superadministrator enters a KLIPY app key (free, Partner Panel at
  partner.klipy.com) in Settings → Messages, and the panel gets a "KLIPY" tab with trending GIFs and search. As
  KLIPY requires, the browser talks to KLIPY directly and the portal does not store the animations: the chat
  keeps an encrypted link, and if KLIPY removes the animation, its title. Without a key nobody contacts KLIPY
  and the CSP does not allow its addresses.
- Chat list: search, "Unread", last message time, muted chats, the number of attachments or "GIF" instead of
  text. Sound and desktop notifications (set per browser); the unread count is in the tab title.
- The superadministrator sees how much space chats take and sets an attachment retention period (default:
  forever). Messages are still never deleted.

**Knowledge base**

- Articles look like Telegraph: a large title, a serif font, full-width images with captions, contents for long
  articles, reading time, print. Tables, strikethrough, task lists.
- Article attachments: add files and images by pasting, dragging or the paperclip. A draft made from a ticket
  takes its public attachments.
- A new editor: a formatting toolbar (headings, lists, quote, code, link, table), side-by-side preview,
  Ctrl+B/I/K/S, a warning about unsaved changes. The article list shows a cover and the start of the text.

**Emails and interface**

- Emails are styled as a card: organization name, request number, a color strip by message meaning, the text in
  a frame, buttons. Service emails to administrators use the same design.
- A livelier home page, a "404" page and a clear error page instead of "Something went wrong!", colored icons in
  empty lists.

**Security and reliability**

- A daily attachment quota per employee (1 GB), checked under a lock; concurrent downloads are limited;
  attachment and avatar uploads get the long upload deadline.
- Text direction override characters are removed from file names, messages, statuses and posts.
- The GIF collection is limited in total size and how often it can grow, and a GIF file is checked by its full
  signature; a GIF is never sent twice, and removing one asks for confirmation. A KLIPY GIF link is accepted
  only from KLIPY's servers and only with safe characters; the employee number sent to KLIPY is anonymous; the
  key is never written to the audit log.
- GIF avatar shrinking keeps its concurrency limit when a request is aborted.

**Fixed**

- A file still uploading when you switch chats or start editing is no longer lost; you can keep attaching files
  while a message is being sent; a file dropped outside the box no longer replaces the portal page; pasting
  text from Word no longer attaches its preview image.
- The "…" and "+" menus are no longer cut off by the list or chat frame (near the bottom they open upwards); the
  message box has no second focus frame; the reaction picker is not hidden behind the edge of the chat; on a
  phone you react from the message menu; search and files on a phone close after jumping to a message; a Back
  button if a chat fails to open.
- The account menu no longer goes under the phonebook card; toasts show above open dialogs.
- Changing the status keeps its expiry; the phonebook no longer flickers avatars while searching; wall replies
  are limited per post, not per page.
- GIF collection errors are translated; "My GIFs" are not downloaded again on every open.
- Saving the attachment retention period no longer resets other Messages settings.

**Upgrade**

- Migrations only add tables, columns and indexes; existing data is untouched: `20261127000000_profile` (profile,
  avatars, wall), `20261127000001_chat_files` (message attachments), `20261127000002_feed` (feed),
  `20261128000000_kb_messenger` (replies, reactions, pins, article attachments), `20261129000000_chat_gifs`
  (My GIFs), `20261130000000_chat_klipy` (KLIPY GIFs).
- KLIPY search stays off until a key is entered.

### 中文

**在线状态与个人状态**

- 类似即时通讯软件的在线状态：在线、离开、请勿打扰、离线。打开的门户页面每分钟报告一次员工在线；10 分钟无操作后显示为
  “离开”。在账户菜单中选择模式：自动、离开、请勿打扰、隐身（同事看到“离线”）。
- “请勿打扰”时通知不会推送到设备，只保留在铃铛中。
- 自定义状态：图标和文字（“休假中”“开会中”“远程办公”或自定义），可设置结束时间：30 分钟、1 小时、4 小时、今天、本周或不清除。

**头像、员工主页、留言墙与动态**

- 在“我的资料”→“同事可见的资料”中上传头像：浏览器将图片裁成正方形并压缩；最大 15 MB 的动态 GIF 由服务器裁成 256 像素
  正方形并保留所有帧（若仍大于 1 MB，则丢弃部分帧并缩小尺寸）。只接受 JPEG、PNG、WebP 和 GIF，并检查文件内容而非扩展名；
  透明图片使用白色背景。
- 员工主页（`/people/<id>`）：头像、在线状态、个人状态、职位、部门、站点、通讯录联系方式、“关于我”和“发消息”按钮。
  头像和在线状态显示在通讯录、账户菜单和“消息”中。
- 员工主页上的留言墙：同事的留言、回复和点赞。主人可以选择谁能发帖：所有同事、仅本人（同事可回复）或关闭。有新留言时
  通知主人，有回复时通知作者；每 10 分钟最多 30 条。
- 菜单中的“动态”：所有同事留言墙上的帖子，最新的在上方，含回复和点赞；新帖子自动出现，也可直接在动态中发帖。
  已关闭的留言墙不会出现在动态中。
- 新权限“管理资料和留言墙”（默认属于超级管理员）：移除他人的头像或留言。该操作记入审计日志。

**消息**

- 熟悉的即时通讯外观：带图案的背景、带尾巴的彩色气泡、时间位于右下角、按日期分隔、进入时的“新消息”标记、群组中彩色的
  头像和名字、大号表情。图片加载时或阅读旧消息时视图不再跳动（底部按钮显示新消息数量）；在手机上会话全屏打开。
- 引用回复、转发到其他会话（含文件）、回应、置顶消息、“正在输入…”，✓ 已发送，✓✓ 已读。格式：**粗体**、_斜体_、
  ~~删除线~~、`代码` 和代码块。输入框随文字增高，↑ 编辑自己的上一条消息。
- 附件：回形针、粘贴或拖放到整个会话区域；每条消息最多 10 个文件，类型和大小限制与工单附件相同（默认 25 MB）。
  图片在会话中以拼贴显示，可全屏翻页查看，其他文件可下载。文件名和内容与文本一样使用门户密钥加密存储；只有聊天成员可以
  打开附件（已退出的成员只能打开退出前发送的附件）。上传后未发送的文件一天后删除。
- 会话内搜索（最近 5000 条消息）以及会话中的所有文件——图片网格和文档，可跳转到对应消息。
- 新的表情面板：分类、按俄文和英文关键词搜索、最近使用。表情在所有电脑上外观一致，包括 Windows 10：Noto 表情集，
  Mac 和 iPhone 上为 Apple 原生表情。
- GIF：个人“我的 GIF”收藏（最多 200 个，每个不超过 10 MB）——可从电脑上传或从会话保存，一键发送。
- 通过 KLIPY 搜索 GIF：超级管理员在“设置”→“消息”中填写 KLIPY 应用密钥（免费，partner.klipy.com 的 Partner Panel），
  面板中即出现“KLIPY”标签页，提供热门 GIF 和搜索。按照 KLIPY 的要求，浏览器直接访问 KLIPY，门户不保存动画：会话中保留
  加密的链接，若 KLIPY 删除了动画则显示其标题。没有密钥时不会访问 KLIPY，CSP 也不放行其地址。
- 会话列表：搜索、“未读”、最后消息时间、静音会话，无文字时显示附件数量或“GIF”。提示音和桌面通知（按浏览器设置）；
  未读数显示在标签页标题中。
- 超级管理员可以查看会话占用的空间，并设置附件保留期限（默认永久）。消息仍然永不删除。

**知识库**

- 文章采用 Telegraph 风格：大标题、衬线字体、带说明的全宽图片、长文目录、阅读时间、打印。支持表格、删除线、任务列表。
- 文章附件：可通过粘贴、拖放或回形针添加文件和图片。由工单生成的草稿会带上工单的公开附件。
- 新的编辑器：格式工具栏（标题、列表、引用、代码、链接、表格）、并排预览、Ctrl+B/I/K/S、未保存更改提醒。
  文章列表显示封面和正文开头。

**邮件与界面**

- 邮件采用卡片样式：组织名称、工单号、按含义区分颜色的色条、带边框的正文、按钮。发给管理员的服务邮件使用同样的样式。
- 首页更生动，新增“404”页面，并以清晰的错误页面取代 “Something went wrong!”，空列表显示彩色图标。

**安全与可靠性**

- 每位员工每日附件配额（1 GB），在锁内检查；限制同时下载数；附件和头像上传使用较长的上传时限。
- 文件名、消息、状态和帖子中的文字方向控制字符会被移除。
- GIF 收藏限制总大小和添加频率，并按完整签名校验 GIF 文件；GIF 不会重复发送，移除时需要确认。KLIPY GIF 链接只接受来自
  KLIPY 服务器且只含安全字符的地址；发给 KLIPY 的员工编号是匿名的；密钥不会写入审计日志。
- 请求中断时 GIF 头像缩小仍遵守并发限制。

**修复**

- 切换聊天或开始编辑时仍在上传的文件不再丢失；发送过程中可以继续添加附件；拖到输入框外的文件不再替换门户页面；
  从 Word 粘贴文本时不再附带其预览图片。
- “…”和“+”菜单不再被列表或会话边框截断（靠近底部时向上展开）；输入框获得焦点时不再出现第二个边框；回应选择器不再被
  会话边缘遮挡；在手机上从消息菜单添加回应；在手机上跳转到消息后搜索和文件面板会关闭；会话打开失败时显示“返回”按钮。
- 账户菜单不再被通讯录卡片遮住；提示消息显示在打开的对话框之上。
- 修改状态不会重置其期限；在通讯录中搜索时头像不再闪烁；留言墙回复按每条帖子限制，而非按整页。
- GIF 收藏的错误信息已翻译；“我的 GIF”不会在每次打开时重新下载。
- 保存附件保留期限不再重置“消息”的其他设置。

**升级**

- 迁移只新增表、列和索引，现有数据不变：`20261127000000_profile`（资料、头像、留言墙）、`20261127000001_chat_files`（消息附件）、
  `20261127000002_feed`（动态）、`20261128000000_kb_messenger`（回复、回应、置顶、文章附件）、`20261129000000_chat_gifs`
  （我的 GIF）、`20261130000000_chat_klipy`（KLIPY GIF）。
- 填写密钥之前，KLIPY 搜索保持关闭。

## 0.2.1 — удобство и исправления после пилота · usability and fixes after the pilot · 试点后的易用性改进与修复

### Русский

**Меню и названия**

- Меню разделено на группы: повседневное сверху, «ИТ-служба», «Справка», «Личное».
- Новые названия: «Сообщения» (было «Переписка», модуль «Коммуникации»), «Очередь заявок» (было «Рабочее
  место»), «Хранилище секретов», «ИИ-помощник», «Active Directory: синхронизация» и «Active Directory:
  изменения» (было «Каталог AD» и «Каталог AD: запись»). В настройках «Почта» — в «Подключениях»,
  «Сообщения» — в «Люди и права». Документация — с теми же названиями.

**ИИ-помощник**

- Запросы к помощнику больше не обрываются через 60 секунд: срок HTTP-запроса считается от тайм-аута
  помощника (предел — 300 секунд) — модели без видеокарты отвечают дольше минуты.
- Страница помощника — как чат: поле ввода внизу, прокрутка, разметка ответа, таймер ожидания и
  «Остановить» (вопрос возвращается в поле). Беседа сохраняется при переходе в другой раздел до перезагрузки
  вкладки; неотвеченный вопрос при уходе прерывается и возвращается в поле.
- «Черновик ответа», «Кратко о заявке» и «Подобрать категорию» — с таймером и «Остановить»; запрос
  прерывается при уходе со страницы. Подсказка категории не перебивает категорию, выбранную вручную, пока
  модель думала. Черновик, запрошенный перед переключением на внутреннюю заметку, не теряется и не
  вставляется дважды.

**Заявки**

- Ответ в решённую или закрытую заявку, который создал новую заявку, открывает её и говорит об этом.
- В отменённой заявке вместо поля ответа — подсказка и ссылка на новую заявку.
- После создания заявки — «Создать ещё»; отправка формы ждёт окончания загрузки вложений.
- Ответы формы категории в карточке — с подписями полей и «Да» / «Нет» вместо ключей и `true` / `false`.
- «Возобновить» для своей заявки в ожидании или отложенной; диалог передачи начинается с текущей линии
  заявки и сбрасывается при закрытии.
- Массовые «Решить» и «Объединить» в очереди — с подтверждением («для 1 заявки», «для 5 заявок»).
- Пока площадок нет, форма новой заявки говорит, что заявку не отправить и где их добавить.
- «Решить все инциденты» проблемы требует код закрытия; сервер проверяет его до начала, а не молча
  отклоняет каждый инцидент.
- Поле ответа подписано для экранного диктора; в карточке заявки подсвечен раздел «Мои заявки».

**Остальное**

- Сообщения: неотправленный текст не теряется при правке другого сообщения и при переходе в другой чат.
- Уведомление отмечается прочитанным при переходе по нему.
- Главная: ошибка загрузки своих заявок видна, счётчик показывает «6+», если заявок больше.
- Поиск по базе знаний без результатов говорит «ничего не нашлось», а не «статей пока нет»; в статьях
  оформлены списки, заголовки, код и цитаты.
- Отчёты: дата «по» по умолчанию — сегодняшняя по местному времени (после полуночи была вчерашней).
- Почта: сохранённый пароль SMTP можно удалить (сервер без входа).
- Подтверждение перед отзывом токена регистрации, рассылкой обновления агентам, отключением ПК, удалением
  правила согласования и повторным запуском мастера настройки.
- Подписи пяти разделов настроек, которых не было в словаре.
- Журналы писем и синхронизации AD показывают статусы словами («В очереди», «Готово»), а не служебными кодами.
- Поиск собеседника в «Сообщениях» без результатов объясняет, что написать можно тому, кто уже входил в портал.
- Адрес `/login` из закладки после входа ведёт на главную, а не на «Страница не найдена».

### English

**Menu and names**

- The menu is split into groups: everyday items on top, then “IT team”, “Help” and “Personal”.
- New names: “Messages” (was the “Communications” module), “Ticket queue” (was “Workspace”), “Secrets
  vault”, “AI assistant”, “Active Directory: sync” and “Active Directory: changes” (was “AD directory” and
  “AD directory: writes”). In settings, “Mail” moved to “Connections” and “Messages” to “People and
  access”. The documentation uses the same names.

**AI assistant**

- Assistant requests are no longer cut off after 60 seconds: the HTTP deadline follows the assistant timeout
  (up to 300 seconds), since CPU-only models take more than a minute to answer.
- The assistant page works like a chat: input at the bottom, scrolling, formatted answers, a wait timer and
  “Stop” (the question goes back to the input). The conversation survives switching sections until the tab
  is reloaded; an unanswered question is aborted on leaving and put back into the input.
- “Draft reply”, “Summary” and “Suggest category” show a timer and “Stop”; the request is aborted when the
  page is left. A category suggestion no longer overrides a category picked by hand while the model was
  thinking. A draft requested before switching to an internal note is neither lost nor inserted twice.

**Tickets**

- A reply to a resolved or closed ticket that created a new ticket now opens it and says so.
- A canceled ticket shows a hint and a link to a new ticket instead of the reply field.
- “Create another” after creating a ticket; the form waits for attachments to finish uploading.
- Category form answers on the ticket card show field labels and “Yes” / “No” instead of keys and
  `true` / `false`.
- “Resume” for your own waiting or on-hold ticket; the transfer dialog starts from the ticket’s current line
  and resets on close.
- Bulk “Resolve” and “Merge” in the queue ask for confirmation, with correct plural forms.
- While there are no sites, the new ticket form says the request cannot be sent and where to add them.
- “Resolve all incidents” of a problem requires a closure code; the server checks it up front instead of
  silently rejecting each incident.
- The reply field has an accessible label; the “My tickets” menu item is highlighted on a ticket card.

**Other**

- Messages: unsent text is kept when editing another message or switching chats.
- A notification is marked as read when it is opened.
- Home: an error loading your tickets is shown, and the counter shows “6+” when there are more.
- A knowledge base search with no results says “nothing found” instead of “no articles yet”; articles render
  lists, headings, code and quotes.
- Reports: the default “to” date is today in local time (after midnight it used to be yesterday).
- Mail: the saved SMTP password can be removed (server without sign-in).
- Confirmation before revoking an enrolment token, rolling out an agent update, deactivating a PC, deleting
  an approval rule and rerunning the setup wizard.
- Labels for five settings sections that were missing from the dictionary.
- The mail and AD sync logs show statuses as words (“Queued”, “Done”) instead of internal codes.
- A people search in Messages with no results explains that you can message those who have signed in before.
- A bookmarked `/login` address leads to the home page after sign-in instead of “Page not found”.

### 中文

**菜单与名称**

- 菜单分组：日常功能在上方，其后为“IT 服务”“帮助”“个人”。
- 新名称：“消息”（原“沟通”模块）、“工单队列”（原“工作台”）、“密钥库”、“AI 助手”、“Active Directory：同步”和
  “Active Directory：变更”（原“AD 目录”和“AD 目录：写入”）。设置中“邮件”移至“连接”，“消息”移至“人员和访问权限”。
  文档使用相同名称。

**AI 助手**

- 助手请求不再在 60 秒后中断：HTTP 时限随助手超时计算（最长 300 秒），无显卡的模型回答需要一分钟以上。
- 助手页面采用聊天形式：输入框在底部、可滚动、回答带格式、显示等待计时和“停止”（问题回到输入框）。切换栏目时对话
  保留，直到刷新标签页；离开时未回答的问题会被中止并放回输入框。
- “回复草稿”“摘要”和“推荐类别”显示计时和“停止”；离开页面时中止请求。模型思考期间手动选择的类别不再被推荐覆盖。
  切换到内部备注前请求的草稿不会丢失，也不会插入两次。

**工单**

- 对已解决或已关闭工单的回复若创建了新工单，现在会打开新工单并给出提示。
- 已取消的工单显示提示和新建工单链接，而不是回复框。
- 创建工单后可“再创建一个”；表单会等待附件上传完成。
- 工单卡片中的类别表单答案显示字段名称和“是/否”，而不是键名和 `true` / `false`。
- 自己的等待中或已挂起工单可“恢复处理”；转交对话框从工单当前线路开始，关闭时重置。
- 队列中的批量“解决”和“合并”需要确认。
- 尚无站点时，新建工单表单会说明无法提交以及在哪里添加站点。
- 问题的“解决全部事件”需要关闭代码；服务器会预先检查，而不是逐个静默拒绝事件。
- 回复框带有无障碍标签；在工单卡片中“我的工单”菜单项保持高亮。

**其他**

- 消息：编辑其他消息或切换聊天时，未发送的文本会保留。
- 打开通知即标记为已读。
- 首页：加载自己的工单出错时会显示，工单较多时计数显示“6+”。
- 知识库搜索无结果时提示“未找到”，而不是“暂无文章”；文章支持列表、标题、代码和引用格式。
- 报表：默认“截止”日期为本地时间的今天（过去午夜后会显示为昨天）。
- 邮件：可删除已保存的 SMTP 密码（无需登录的服务器）。
- 撤销注册令牌、向代理推送更新、停用电脑、删除审批规则和重新运行设置向导前需要确认。
- 补充词典中缺失的五个设置栏目说明。
- 邮件和 AD 同步日志以文字显示状态（“排队中”“完成”），而不是内部代码。
- 在“消息”中搜索联系人无结果时，会说明只能给登录过门户的员工发消息。
- 从书签打开 `/login` 登录后进入首页，而不是“页面未找到”。

## 0.2.0 — оборудование, проблемы и изменения, хранилище секретов, помощник, мониторинг, вход через домен · hardware, problems and changes, secrets vault, assistant, monitoring, domain sign-in · 设备、问题与变更、密钥库、助手、监控、域登录

### Русский

**Оборудование**

- Выдача, возврат на склад и передача устройства с историей в карточке; «Моё оборудование» для сотрудника.
- Импорт каталога из CSV (`;` или `,`, UTF-8): проверка без записи с ошибками по строкам, затем импорт;
  заголовки — на русском, английском или китайском, доп. поля типа — по ключу или названию.
- «Найденные ПК»: ПК с агентом, которых нет в каталоге, принимаются в каталог после проверки инженером
  (ОС, IP, модель и серийный номер — из сведений агента) или отклоняются.
- Агент присылает оборудование и программы ПК (SMBIOS, процессор, память, диски, «Программы и компоненты»)
  при запуске и раз в сутки; в карточке ПК — эти сведения, в «Компьютеры» — поиск «Где установлена программа».
- CMDB: типы «Сервер» и «Сервис / ИС», связи между объектами (виды связей задаёт администратор),
  «Что затронет отказ» по связям с влиянием, карта зависимостей, предложения связей с подтверждением
  инженером, жизненный цикл по типам (состояния и разрешённые переходы).
- Лицензии ПО: купленные места и срок; установки считаются по программам из отчётов агента, лишние
  установки и истекающие лицензии отмечаются.
- Импорт из NetBox: устройства и виртуальные машины по API-токену раз в сутки; в каталог — после проверки
  инженером, принятые карточки сами не меняются.

**Проблемы и изменения**

- Новые типы заявок для инженеров: «Проблемы» (причина, обходное решение, известная ошибка, связанные
  инциденты, решение всех инцидентов одним ответом) и «Изменения» (риск, план, откат, окно работ).
- Согласование изменений по правилам «категория + уровень риска → согласующий»: решение в «Согласованиях»,
  отказ возвращает на доработку, правка начинает согласование заново, выполнить можно только согласованное.

**Хранилище секретов**

- Раздел «Секреты» для паролей служебных учёток и ключей: значение хранится зашифрованным, доступ задаётся
  у каждого секрета сотрудникам или ролям портала (карточка, значение, управление), а не группами AD.
- Показ значения — отдельное право, по кнопке и с причиной; каждый показ пишется в журнал аудита, само
  значение в журнал не попадает.

**Помощник**

- Помощник на своей модели за OpenAI-совместимым API (vLLM, Ollama и другие на отдельном сервере):
  ответы по базе знаний со ссылками на статьи, подсказка категории новой заявки, для инженеров — черновик
  ответа заявителю и краткое содержание заявки.
- Модели уходит только то, что пользователь и так видит; беседа не сохраняется; помощник только советует
  и ничего не делает сам. Включает и настраивает суперадминистратор, ключ API хранится зашифрованным.

**Мониторинг**

- Приём оповещений Zabbix, Prometheus Alertmanager и других систем по вебхуку с токеном источника:
  уведомление суперадминистраторам и, по порогу важности, заявка в канале «Мониторинг»; повтор не создаёт
  новую заявку, восстановление закрывает оповещение.
- Оповещения привязываются к объектам CMDB по узлу (название, IP, ПК с агентом); «Состояние сервисов»
  на главной инженера учитывает и аварии того, от чего сервис зависит.

**Вход и уведомления**

- Вход через домен без пароля (Kerberos) кнопкой «Войти через домен»: включается в «Безопасность», работает
  только из сетей организации, сеанс помечается методом входа.
- Вход через провайдера OpenID Connect (Keycloak, ADFS, Entra ID): код авторизации с PKCE, проверка подписи
  ID-токена (RS256, ES256), учётка из зеркала AD по логину, UPN или подтверждённой почте. Секрет клиента
  хранится зашифрованным. Из интернета вход включается отдельно и закрыт для тех, кому нужен код из приложения.
- Уведомления о заявках в Mattermost, Rocket.Chat, Slack (входящий вебхук) и Telegram (бот): событие, номер,
  тема, статус и ссылка, без текстов комментариев.

**Приложение на телефоне и уведомления на устройство**

- Портал устанавливается как приложение (PWA) на телефон и компьютер: значок, отдельное окно.
- Уведомления на устройство (Web Push), даже когда вкладка закрыта. Включает администратор («Система»),
  подписывает своё устройство сотрудник в профиле. Сообщения зашифрованы ключом браузера (RFC 8291) и подписаны
  ключом портала (VAPID); адреса подписок — только служб push браузеров. По умолчанию без темы заявки.
- Нативных приложений из магазинов нет: их заменяет PWA.

**Пароль домена**

- Смена своего пароля AD в «Моём профиле» (включается в настройках безопасности, нужен LDAPS). Портал входит
  под сотрудником со старым паролем, политику паролей проверяет домен. Неверный старый пароль считается
  неудачной попыткой входа; после смены закрываются сеансы на других устройствах.
- Решение о входе и синхронизации через Entra ID и Google Workspace и о нескольких доменах — ADR-0006.

**Резервные копии и масштаб**

- Сколько копий хранить (1–365) и проверять ли каждую — в «Системе» → «Резервная копия». Проверка читает дамп
  `pg_restore --list`, испорченная копия не сохраняется, суперадминистраторы получают уведомление.
- `pult backup` учитывает эти настройки и записывает результат, как ночная задача.
- Новый документ `docs/scale.md`: оценка оборудования, проверка нагрузки, несколько копий сервера, кластер
  PostgreSQL, установка без Интернета. Работа на 100 000+ сотрудников пока не подтверждена испытаниями.

**Расширения**

- Расширения — внешние сервисы по манифесту (ADR-0005): установка из файла, по адресу или из каталога
  организации. Портал показывает запрошенные права, выдаёт токен API только на чтение и подписанный вебхук,
  добавляет ссылки в меню по правам. Вебхук с событиями заявок — только у расширения, которое просит право
  `helpdesk.ticket.work`. Выключение отзывает токен; всё записывается в аудит.

**Коммуникации**

- Новый модуль «Коммуникации» (выключен, пока его не включит суперадминистратор): личные диалоги и групповые
  чаты. Читают только участники, текст хранится зашифрованным, удалять сообщения нельзя, правка — 15 минут с
  сохранением версий. Состав ведут владелец и администраторы чата, бывшие участники читают историю до выхода.
  Учётки, отключённые в AD, выбывают из групповых чатов, владение переходит администратору чата. Суперадминистратор
  видит групповые чаты без сообщений, назначает владельца и смотрит обезличенную статистику.

**Удалённая поддержка**

- Агент для Linux (systemd): кто вошёл (локально, SSH, XRDP), ОС, адреса и инвентаризация, включая пакеты dpkg
  или rpm. Подключения к сеансу на Linux нет — портал так и отвечает. Установка — руководство администратора,
  раздел 10.
- Helper: `register --run-as ДОМЕН\имя` — «Управление компьютером» и PowerShell запускаются через `runas /netonly`
  под админской учёткой инженера (аналог NetOnly), теневое подключение спрашивает её учётные данные.

**Самообслуживание**

- Каталог услуг: категории заявок карточками по разделам, с описанием и поиском; карточка открывает форму заявки
  с этой категорией и её полями. Описание категории задаётся в настройках заявок.
- Подробный опрос после решения: к оценке «хорошо / плохо» — необязательные баллы 1–5 за скорость, качество
  решения и вежливость. Средние баллы и число ответов — в отчётах и выгрузке.

**Публикация в Интернет**

- `pult edge nginx` выдаёт готовую конфигурацию пограничного прокси nginx для узла в DMZ: TLS, ограничение
  частоты входа и запросов, закрытые снаружи API агентов и helper, метрики и Kerberos, лимит размера запроса,
  защищённый `X-Forwarded-For`, проверка сертификата портала, журнал. Отвечает только на внешнее имя портала:
  запросы с другим именем закрываются без ответа. Порядок — go-live.md.

**Обновление с 0.1.0**

- Миграции применяются автоматически. Агент 0.1.0 продолжает работать; сведения об оборудовании присылает
  агент 0.2.0.

### English

**Hardware**

- Issue, return to stock and transfer a device, with history on its card; "My equipment" for employees.
- CSV catalog import (`;` or `,`, UTF-8): a dry run with per-row errors, then the import; headers in Russian,
  English or Chinese, type-specific fields by key or label.
- "Discovered PCs": PCs with the agent that are not in the catalog are added after an engineer reviews them
  (OS, IP, model and serial number come from the agent) or rejected.
- The agent sends PC hardware and software (SMBIOS, CPU, memory, disks, "Programs and Features") at startup
  and once a day; the PC card shows them, and "Computers" has a "Where is a program installed" search.
- CMDB: "Server" and "Service / IS" types, relations between items (relation types are set by an
  administrator), "What a failure affects" along relations with impact, a dependency map, relation suggestions
  confirmed by an engineer, and a per-type lifecycle (states and allowed transitions).
- Software licenses: purchased seats and expiry; installations are counted from the programs in agent reports,
  and over-used or expiring licenses are flagged.
- NetBox import: devices and virtual machines via an API token once a day; they enter the catalog after an
  engineer reviews them, and accepted cards are not changed automatically.

**Problems and changes**

- New ticket types for engineers: "Problems" (cause, workaround, known error, linked incidents, resolving all
  incidents with one reply) and "Changes" (risk, plan, rollback, work window).
- Change approval by "category + risk level → approver" rules: decisions in "Approvals", a rejection sends the
  change back for rework, editing restarts the approval, only an approved change can be carried out.

**Secrets vault**

- A "Secrets" section for service account passwords and keys: the value is stored encrypted, access is set
  per secret for employees or portal roles (card, value, manage) rather than by AD groups.
- Showing a value is a separate permission, on a button and with a reason; every view is recorded in the
  audit log, the value itself never is.

**Assistant**

- An assistant on your own model behind an OpenAI-compatible API (vLLM, Ollama and others on a separate
  server): answers from the knowledge base with links to articles, a category hint for new tickets, and for
  engineers a reply draft and a ticket summary.
- The model receives only what the user can already see; the conversation is not saved; the assistant only
  advises and does nothing by itself. A superadmin turns it on and sets it up; the API key is stored encrypted.

**Monitoring**

- Alerts from Zabbix, Prometheus Alertmanager and other systems arrive by webhook with a per-source token:
  a notification to superadmins and, above a severity threshold, a ticket in the "Monitoring" channel;
  repeats do not create new tickets, recovery closes the alert.
- Alerts are matched to CMDB items by host (name, IP, PC with the agent); "Service status" on the engineer
  home page also reflects failures of what a service depends on.

**Sign-in and notifications**

- Passwordless domain sign-in (Kerberos) with the "Sign in with domain account" button: turned on in
  "Security", works only from organization networks, the session records the sign-in method.
- Sign-in through an OpenID Connect provider (Keycloak, ADFS, Entra ID): authorization code with PKCE, ID token
  signature check (RS256, ES256), the account comes from the AD mirror by login, UPN or verified email. The
  client secret is stored encrypted. Sign-in from the internet is a separate option and is closed to users who
  need an authenticator code.
- Ticket notifications to Mattermost, Rocket.Chat, Slack (incoming webhook) and Telegram (bot): event, number,
  subject, status and link, without comment texts.

**Phone app and device notifications**

- The portal installs as an app (PWA) on phones and computers: an icon and its own window.
- Device notifications (Web Push), even when the tab is closed. The administrator enables them (System), and
  employees subscribe their own devices in the profile. Messages are encrypted with the browser's key (RFC 8291)
  and signed with the portal's key (VAPID); subscriptions are accepted only for the browsers' push services. By
  default the ticket subject is not included.
- There are no native apps in app stores: the PWA replaces them.

**Domain password**

- Employees change their own AD password under My profile (enabled in security settings, requires LDAPS). The
  portal signs in as the employee with the old password; the domain checks its password policy. A wrong old
  password counts as a failed sign-in; after the change, sessions on other devices are closed.
- The decision on sign-in and sync via Entra ID and Google Workspace and on several domains — ADR-0006.

**Backups and scale**

- How many backups to keep (1–365) and whether to verify each one — under System → Backup. Verification reads
  the dump with `pg_restore --list`; a damaged backup is not kept and super administrators are notified.
- `pult backup` follows these settings and records the result, like the nightly job.
- New document `docs/scale.md` (in Russian): hardware estimates, load testing, several server copies, a
  PostgreSQL cluster, installation without Internet access. Operation at 100,000+ employees is not yet
  confirmed by tests.

**Extensions**

- Extensions are external services described by a manifest (ADR-0005): install from a file, by address or
  from the organization's catalog. The portal shows the requested rights, issues a read-only API token and a
  signed webhook, and adds menu links by rights. A webhook with ticket events requires the extension to ask for
  `helpdesk.ticket.work`. Disabling revokes the token; everything is audited.

**Communications**

- New "Communications" module (off until a superadministrator turns it on): direct messages and group chats.
  Only participants can read them, the text is stored encrypted, messages cannot be deleted, and editing is
  possible for 15 minutes with previous versions kept. The owner and chat administrators manage membership, and
  former members read the history up to the moment they left. Accounts disabled in AD leave group chats, and
  ownership passes to a chat administrator. A superadministrator sees group chats without messages, assigns
  owners and views anonymous statistics.

**Remote support**

- An agent for Linux (systemd): who is signed in (locally, SSH, XRDP), the OS, addresses and inventory, including
  dpkg or rpm packages. Connecting to a Linux session is not supported, and the portal says so. Installation is
  described in the administrator guide, section 10.
- Helper: `register --run-as DOMAIN\name` starts Computer Management and PowerShell through `runas /netonly` with
  the engineer's admin account (a NetOnly equivalent); shadowing asks for that account's credentials.

**Self-service**

- Service catalog: ticket categories as cards grouped by section, with descriptions and search; a card opens the
  request form with that category and its fields. Category descriptions are set in the ticket settings.
- Detailed survey after resolution: optional 1–5 scores for speed, solution quality and courtesy alongside the
  good/bad rating. Average scores and response counts appear in reports and exports.

**Internet publishing**

- `pult edge nginx` prints a ready nginx edge-proxy configuration for a DMZ host: TLS, sign-in and request rate
  limits, agent and helper APIs, metrics and Kerberos closed from outside, a request size limit, a tamper-proof
  `X-Forwarded-For`, verification of the portal's certificate, and a log. It answers only for the portal's
  external name: requests for any other name are closed without a response. See go-live.md.

**Upgrading from 0.1.0**

- Migrations run automatically. Agent 0.1.0 keeps working; hardware details require agent 0.2.0.

### 中文

**设备**

- 设备的发放、退回库存和转交，卡片中保留历史记录；员工可查看“我的设备”。
- 从 CSV 导入目录（`;` 或 `,`，UTF-8）：先试运行并按行显示错误，再正式导入；表头可用俄文、英文或中文，
  类型的附加字段按键名或名称匹配。
- “发现的电脑”：安装了代理但不在目录中的电脑，经工程师审核后加入目录（操作系统、IP、型号和序列号取自代理），
  或予以拒绝。
- 代理在启动时和每天一次发送电脑的硬件和软件信息（SMBIOS、处理器、内存、磁盘、“程序和功能”）；
  电脑卡片显示这些信息，“计算机”页面提供“程序安装在哪些电脑上”搜索。
- CMDB："服务器"和"服务 / 信息系统"类型，对象之间的关系（关系类型由管理员设置），沿有影响的关系分析
  "故障影响范围"，依赖关系图，由工程师确认的关系建议，以及按类型的生命周期（状态和允许的转换）。
- 软件许可证：已购席位和有效期；安装数根据代理报告中的程序统计，超额安装和即将到期的许可证会被标记。
- 从 NetBox 导入：每天通过 API 令牌读取设备和虚拟机；经工程师审核后才进入目录，已接受的卡片不会自动更改。

**问题与变更**

- 面向工程师的新工单类型：“问题”（原因、临时解决方案、已知错误、关联事件、一次回复解决所有事件）和
  “变更”（风险、计划、回退、工作时间窗口）。
- 按“类别 + 风险级别 → 审批人”规则审批变更：在“审批”中决定，拒绝会退回修改，修改会重新开始审批，
  只有已批准的变更才能执行。

**密钥库**

- 用于服务账户密码和密钥的“密钥”栏目：值加密存储，访问权限按每个密钥授予员工或门户角色（卡片、值、管理），
  而不是按 AD 组。
- 显示值是单独的权限，需点击按钮并可填写原因；每次查看都记录在审计日志中，值本身从不写入日志。

**助手**

- 基于 OpenAI 兼容 API 的自有模型助手（部署在独立服务器上的 vLLM、Ollama 等）：根据知识库回答问题并附上
  文章链接，为新工单建议类别，并为工程师生成给申请人的回复草稿和工单摘要。
- 模型只会收到用户本来就能看到的内容；对话不会保存；助手只提供建议，不会自行执行任何操作。由超级管理员
  启用和配置，API 密钥加密存储。

**监控**

- 通过带来源令牌的 Webhook 接收 Zabbix、Prometheus Alertmanager 等系统的告警：通知超级管理员，
  超过严重级别阈值时在“监控”渠道创建工单；重复告警不会创建新工单，恢复后告警关闭。
- 告警按主机（名称、IP、装有代理的电脑）关联到 CMDB 对象；工程师主页上的“服务状态”也会反映服务所依赖对象的故障。

**登录与通知**

- 通过“使用域账户登录”按钮进行无密码域登录（Kerberos）：在“安全”中开启，仅限组织网络，会话记录登录方式。
- 通过 OpenID Connect 提供方登录（Keycloak、ADFS、Entra ID）：使用 PKCE 的授权码流程，校验 ID 令牌签名
  （RS256、ES256），按登录名、UPN 或已验证的邮箱从 AD 镜像中匹配账户。客户端密钥加密存储。从互联网登录需
  单独开启，且需要身份验证器代码的用户无法使用。
- 工单通知发送到 Mattermost、Rocket.Chat、Slack（传入 Webhook）和 Telegram（机器人）：事件、编号、主题、
  状态和链接，不包含评论内容。

**手机应用与设备通知**

- 门户可作为应用（PWA）安装到手机和计算机：有图标和独立窗口。
- 设备通知（Web Push），即使标签页已关闭也能收到。由管理员在“系统”中启用，员工在个人资料中订阅自己的设备。
  消息使用浏览器密钥加密（RFC 8291）并以门户密钥签名（VAPID）；只接受浏览器推送服务的订阅地址。默认不包含工单主题。
- 应用商店中没有原生应用：由 PWA 代替。

**域密码**

- 员工可在“我的资料”中更改自己的 AD 密码（在安全设置中启用，需要 LDAPS）。门户以员工身份用旧密码登录，
  密码策略由域检查。旧密码错误计为一次登录失败；更改后会关闭其他设备上的会话。
- 关于通过 Entra ID 和 Google Workspace 登录与同步以及多个域的决定——见 ADR-0006。

**备份与规模**

- 保留多少个备份（1–365）以及是否校验每个备份——在“系统”→“备份”中设置。校验使用 `pg_restore --list`
  读取转储；损坏的备份不会保留，并通知超级管理员。
- `pult backup` 遵循这些设置并记录结果，与夜间任务相同。
- 新文档 `docs/scale.md`（俄语）：硬件估算、负载测试、多个服务器副本、PostgreSQL 集群、无 Internet 安装。
  100,000 名以上员工规模的运行尚未经过测试确认。

**扩展**

- 扩展是按清单描述的外部服务（ADR-0005）：可从文件、地址或组织目录安装。门户会显示所请求的权限，发放只读
  API 令牌和签名 Webhook，并按权限添加菜单链接。带工单事件的 Webhook 要求扩展申请 `helpdesk.ticket.work` 权限。
  停用会撤销令牌；所有操作都会记入审计。

**沟通**

- 新增“沟通”模块（在超级管理员开启前为关闭状态）：私人对话和群聊。只有参与者可以阅读，文本加密存储，消息不可
  删除，可在 15 分钟内编辑并保留历史版本。成员由所有者和聊天管理员管理，前成员可阅读其退出前的历史记录。
  在 AD 中停用的账户会退出群聊，所有权转交给聊天管理员。超级管理员可查看不含消息的群聊、指定所有者并查看匿名统计。

**远程支持**

- 适用于 Linux（systemd）的代理：谁已登录（本地、SSH、XRDP）、操作系统、地址和资产清单（包括 dpkg 或 rpm 软件包）。
  不支持连接到 Linux 会话，门户会如实提示。安装说明见管理员指南第 10 节。
- Helper：`register --run-as 域\名称` 通过 `runas /netonly` 以工程师的管理员账户启动“计算机管理”和 PowerShell
  （类似 NetOnly），影子连接会询问该账户的凭据。

**自助服务**

- 服务目录：工单类别按分区以卡片显示，带描述和搜索；点击卡片即打开含该类别及其字段的工单表单。类别描述在工单设置中填写。
- 解决后的详细调查：在“好/差”评价之外，可选为速度、解决质量和礼貌打 1–5 分。平均分和答复数显示在报表和导出中。

**发布到互联网**

- `pult edge nginx` 为 DMZ 主机生成现成的 nginx 边缘代理配置：TLS、登录与请求频率限制、对外关闭代理与 helper API、
  指标和 Kerberos、请求大小限制、防伪造的 `X-Forwarded-For`、验证门户证书以及日志。仅响应门户的外部名称：
  其他名称的请求会被直接关闭、不作应答。步骤见 go-live.md。

**从 0.1.0 升级**

- 数据库迁移自动执行。0.1.0 版代理可继续使用；硬件信息需要 0.2.0 版代理。

## 0.1.0 — первый открытый выпуск · first public release · 首个公开版本

### Русский

**Портал**

- Вход паролем Windows: AD по LDAPS или StartTLS, перебор контроллеров, понятные сообщения об отключённой,
  истёкшей и требующей смены пароля учётке.
- Проверка билета Kerberos (MIT GSSAPI по keytab): страница «Состояние» показывает, распознаёт ли портал
  учётку ПК. Это подготовка к входу без пароля; сам вход по билету в 0.1.0 ещё не сделан.
- Второй фактор (TOTP: Яндекс Ключ, Google/Microsoft Authenticator, FreeOTP) по желанию для входа из
  интернета; роли, которым он обязателен, отмечаются в настройках. Неудачи снаружи считаются отдельно.
- Роли и права, площадки, журнал аудита с цепочкой хешей, профиль пользователя (тема, язык, форматы, свои
  сеансы и выход на других устройствах).
- Справочник сотрудников: синхронизация с AD, связывание учёток, поиск с исправлением раскладки, импорт.
- Заявки: категории, шаблоны, SLA по рабочему календарю, назначение по площадкам, вложения, база знаний,
  объявления, повторяющиеся заявки, правила автоматизации, уведомления в портале и по почте.
- Каталог AD и доступы: запросы на доступ с согласованием, операции в AD через отдельную учётку.
- Удалённая поддержка: агент на ПК (сеансы пользователей, подписанные обновления), helper инженера.
- Телефония: журнал звонков, звонок из справочника.
- Интерфейс, письма и ошибки на русском, английском и китайском.

**Установка и эксплуатация**

- Пакет `.deb` для Debian 13 и Ubuntu 24.04+: ставит PostgreSQL, создаёт базу, ключ шифрования и временный
  сертификат, запускает службу; обновление с резервной копией, миграциями одной транзакцией и откатом.
- `install.sh`: проверка сервера перед установкой (система, порт 443, имя, время, PostgreSQL, LDAPS
  контроллеров, контрольная сумма пакета).
- Docker Compose (`deploy/compose.yml`).
- Мастер первого запуска в браузере: домен, администратор, организация.
- Сертификат портала из админки или файлами, вторая пара для другого имени (SNI), работа за обратным прокси.
- Ежедневные резервные копии без ключа шифрования, метрики Prometheus.
- Агент для Windows — MSI; выпуск собирается из тега в GitHub Actions.

### English

**Portal**

- Sign-in with the Windows password: AD over LDAPS or StartTLS, controller failover, clear messages for a
  disabled or expired account and for an account that must change its password.
- Kerberos ticket check (MIT GSSAPI with a keytab): the "Status" page shows whether the portal recognizes the
  PC account. This is groundwork for sign-in without a password; ticket-based sign-in itself is not
  implemented in 0.1.0.
- Optional second factor (TOTP: Yandex Key, Google/Microsoft Authenticator, FreeOTP) for sign-in from the
  internet; the roles that require it are marked in the settings. Failures from outside are counted separately.
- Roles and permissions, sites, an audit log with a hash chain, a user profile (theme, language, formats, own
  sessions and signing out on other devices).
- Staff directory: synchronization with AD, account linking, search that corrects the keyboard layout, import.
- Tickets: categories, templates, SLA on a working calendar, assignment by site, attachments, knowledge base,
  announcements, recurring tickets, automation rules, notifications in the portal and by e-mail.
- AD directory and access: access requests with approval, AD operations through a separate account.
- Remote support: PC agent (user sessions, signed updates), engineer helper.
- Telephony: call log, click-to-call from the directory.
- Interface, e-mails and error messages in Russian, English and Chinese.

**Installation and operations**

- `.deb` package for Debian 13 and Ubuntu 24.04+: installs PostgreSQL, creates the database, the encryption
  key and a temporary certificate, starts the service; updates with a backup, migrations in one transaction
  and rollback.
- `install.sh`: server check before installation (system, port 443, name, time, PostgreSQL, controller LDAPS,
  package checksum).
- Docker Compose (`deploy/compose.yml`).
- First-run wizard in the browser: domain, administrator, organization.
- Portal certificate from the admin panel or from files, a second pair for another name (SNI), operation
  behind a reverse proxy.
- Daily backups without the encryption key, Prometheus metrics.
- Windows agent as an MSI; releases are built from a tag in GitHub Actions.

### 中文

**门户**

- 使用 Windows 密码登录：通过 LDAPS 或 StartTLS 连接 AD，多个域控制器自动切换，对已禁用、已过期以及
  需要修改密码的账户给出清晰提示。
- Kerberos 票据检查（MIT GSSAPI，使用 keytab）："状态"页面显示门户能否识别电脑账户。这是为免密码登录
  所做的准备；基于票据的登录本身在 0.1.0 中尚未实现。
- 从互联网登录时可选第二因素（TOTP：Yandex Key、Google/Microsoft Authenticator、FreeOTP）；必须使用它的
  角色在设置中标记。来自外部的登录失败单独计数。
- 角色与权限、站点、带哈希链的审计日志、用户个人资料（主题、语言、格式、自己的会话以及在其他设备上
  退出登录）。
- 员工通讯录：与 AD 同步、账户关联、可自动纠正键盘布局的搜索、导入。
- 工单：类别、模板、按工作日历计算的 SLA、按站点分配、附件、知识库、公告、周期性工单、自动化规则、
  门户内通知和邮件通知。
- AD 目录与访问权限：带审批的访问申请，通过独立账户执行 AD 操作。
- 远程支持：电脑代理程序（用户会话、签名更新），工程师辅助程序。
- 电话系统：通话记录，从通讯录直接拨号。
- 界面、邮件和错误信息提供俄语、英语和中文。

**安装与运维**

- 适用于 Debian 13 和 Ubuntu 24.04+ 的 `.deb` 软件包：安装 PostgreSQL，创建数据库、加密密钥和临时证书，
  启动服务；更新时先备份，在单个事务中执行迁移，失败时回滚。
- `install.sh`：安装前检查服务器（系统、443 端口、名称、时间、PostgreSQL、域控制器 LDAPS、软件包校验和）。
- Docker Compose（`deploy/compose.yml`）。
- 浏览器中的首次运行向导：域、管理员、组织。
- 门户证书可从管理界面或文件设置，可为另一个名称配置第二对证书（SNI），支持在反向代理后运行。
- 不含加密密钥的每日备份，Prometheus 指标。
- Windows 代理程序以 MSI 提供；发布版本由 GitHub Actions 根据标签构建。
