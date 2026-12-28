# design.md: устройство реализации

Дополняет protocol.md и plugins.md. Решения приняты оркестратором 29.12.2026 по поручению владельца.

## Крейты

| Путь | Пакет / бинарник | Что внутри |
|---|---|---|
| `crates/proto` | `homectl-proto` | кадры, сообщения, трейты |
| `crates/noise` | `homectl-noise` | Noise IK без ввода-вывода: `Initiator`, `Responder`, `Session` (encrypt/decrypt), генерация ключей |
| `crates/manifest` | `homectl-manifest`, бинарник `homectl-sign` (feature `cli`) | манифест, проверка и создание подписи, `keygen`, `sign` |
| `crates/module-sdk` | `homectl-module-sdk` | цикл stdin/stdout для модулей |
| `crates/agent` | `homectl-agent` | агент, без tokio |
| `crates/server` | `homectl-server` | сервер, lib + bin, чтобы тесты поднимали его в процессе |
| `modules/exec`, `files`, `processes`, `screenshot` | одноимённые бинарники | модули |

## Строка подключения

`hc1.` + base64url без `=` от JSON:

```json
{"e":[{"u":"wss://node.example.com/agent","k":"<base64 публичного ключа сервера>","p":10}],"t":"<токен>"}
```

`p`: приоритет, меньше значит важнее. Агент принимает строку через `-install --connect <строка>`, `--connect-file <путь>`
или запрос в консоли. `ws://` разрешён только для loopback и частных адресов (шифрует всё равно Noise).

## Где лежат ключи и данные

| Что | Где |
|---|---|
| Агент, служба Windows | ключ и конфиг в `%ProgramData%\homectl\` (только SYSTEM и Administrators), программа и модули в `%ProgramFiles%\homectl\` (Users: чтение и запуск); владелец и ACL задаются явно при установке |
| Агент, пользователь Windows | `%LOCALAPPDATA%\homectl\` |
| Агент, служба Linux | `/etc/homectl/` (ключ, конфиг, 0600), программа и модули в `/opt/homectl/` |
| Агент, пользователь Linux | `~/.local/share/homectl/`, 0700 |
| Сервер | `--data <каталог>`: `server.key` (0600), `homectl.db`, `artifacts/`, `inputs/`, `packages/` |
| Ключ подписи | `%USERPROFILE%\.homectl\sign.key` на основном ПК; в репозиторий и на VPS не попадает; зашифрован паролем (argon2id + ChaCha20-Poly1305), без пароля только с явным `--no-passphrase` для тестов |

Публичный ключ подписи вшивается при сборке из переменной `HOMECTL_SIGN_PUBKEY` (base64). Без неё сборка идёт,
но любая подпись считается неверной. Закрытый ключ агента и токены в логи не пишутся.
Конфиг агента `config.json`: `endpoints`, `disabled_modules`, `allow_unsigned_modules`, `run_user`, `mdns`.
Имена `service_name` и `bin_name` лежат в `install.json` рядом с программой (protocol.md, 10а).
Запись всех файлов состояния: временный файл, fsync, переименование.

## Сервер

`homectl-server --data DIR [--panel 127.0.0.1:7080] [--agents 127.0.0.1:7081] [--public-node-url URL] [--public-panel-url URL]`

- `homectl-server init --data DIR` создаёт ключ, базу и администратора: пароль спрашивает дважды без показа (через канал читает одну строку), печатает секрет TOTP и `otpauth://` один раз. Существующего администратора не перезаписывает.
- `homectl-server reset-admin --data DIR` задаёт новый пароль и новый TOTP и закрывает все сессии, в том числе при работающем сервере. Машины, токены LLM и ключ сервера не меняются. В журнале `admin.reset`.
- `homectl-server enroll --data DIR --name ИМЯ [--ttl-h 1..24] [--token-file ФАЙЛ]`: регистрация с самого сервера, работает и при запущенном.
- `server.key`: base64 закрытого ключа X25519 и перевод строки; существующий файл не заменяется.
- Панель и агенты на разных портах. Порт агентов отдаёт только `/agent`.
- SQLite в одном потоке-владельце, запросы через канал. WAL. Миграции по `user_version`.
- Проверка `Origin` сравнивает с `--public-panel-url`. `Secure` у cookie снимается, только если этот URL `http://` на loopback.

### Вход в панель

- Пароль: argon2id. TOTP: SHA-1, 6 цифр, 30 с, окно ±1, использованный шаг повторно не принимается.
- `POST /api/v1/login {"password","totp"}` → cookie `hc_session` (32 случайных байта, в базе только SHA-256), 30 дней, скользящий срок. `POST /api/v1/logout`.
- Ограничение: 5 неудач за 15 минут с адреса (IPv6 по /64), дальше `429`. Общий порог только замедляет ответ, чтобы чужой не запер владельца. Из `X-Forwarded-For` берётся последний адрес. Одновременно не более двух проверок argon2, вне потоков tokio. Ответ одинаковый при неверном пароле и TOTP.
- Все изменяющие запросы панели требуют верный `Origin`.
- CSP: `script-src 'self'` без послаблений; `style-src 'self' 'unsafe-inline'`, иначе xterm.js останется без размеров и цветов; чужие строки (`hostname`, `meta`, вывод) панель вставляет только через `textContent`.

### Остальной API панели (cookie)

| Запрос | Смысл |
|---|---|
| `POST /api/v1/enroll` `{"name"}` | строка подключения, токен на 15 минут |
| `PATCH /api/v1/machines/{id}` `{"name","groups"}`, `DELETE` | переименовать, отозвать ключ |
| `GET/POST/DELETE /api/v1/tokens` | токены LLM `hcl_<43 символа>`: `name`, `machines`, `actions`; показывается один раз |
| `PUT /api/v1/tokens/{id}/modes/{machine}` `{"mode","ttl_s"}` | режим LLM |
| `POST /api/v1/llm/stop` | «Стоп» |
| `GET /api/v1/approvals`, `POST /api/v1/approvals/{id}` `{"decision":"once|always|15m|deny"}` | подтверждения |
| `GET/POST/PUT/DELETE /api/v1/scripts` | сценарии: `name`, `module`, `action`, `args` |
| `GET /api/v1/audit?before=&limit=` | журнал, только добавление |
| `POST /api/v1/agent-updates` | загрузка подписанного агента, multipart как у модулей |
| `GET /api/v1/events` | WebSocket панели: изменения машин, задач и подтверждений |

Ошибки: `{"error":{"code","message"}}`. Токен LLM видит только разрешённые ему машины; чужое отвечает `404`.
Группа в `POST /tasks` создаёт по задаче на машину: `{"tasks":[id,...]}`.

Точный вид (панель написана под него):

- `GET /machines`: у машины есть `update`, последнее обновление агента: `null` или `{"version","state","reason","at"}`. `state`: `offered` (остаётся, если машина не ответила), `refused` (`reason` из раздела «Агент», незнакомая причина это `other`), `failed` (вернулась прежняя версия), `done` (агент подключился с этой версией; после неудачного испытания сменится на `failed`). При каждой смене в `/events` уходит `machine`; итоги, до 8 на предложение, пишутся в журнал: `machine.update_result` с `version`, `state`, `reason`.
- `GET /approvals`: `{"approvals":[{"id","token","machine","module","action","args","run_as","expires_at","input":{"size","sha256"},"online","ttl_s"}],"rules":[{"id","token","machine","module","action","args","run_as"}],"grants":[{"token","machine","expires_at"}]}`; `token` и `machine` это id, `grants` это действующие «15 минут». `online`: на связи ли машина-исполнитель (у `core.wol` это сосед, а `machine` та, которую будят); `ttl_s`: сколько задача может ждать её после подтверждения.
- `DELETE /approvals/rules/{id}` отзывает «всегда»; `DELETE /approvals/grants/{token}/{machine}` отзывает «15 минут».
- `GET /tokens`: `{"tokens":[{"id","name","machines":[id],"actions":["exec.run"],"modes":[{"machine","mode","expires_at","after"}]}]}`; `after` есть только у `full`: режим, который вернётся после срока и после «Стоп»; нет записи в `modes` значит `ask`. `POST` отвечает `{"id","token"}`. `actions` пустой: никаких, `"*"`: все.
- `PUT .../modes/{machine}`: `ttl_s` только для `full`; `null` бессрочно, без поля 3600.
- `GET /scripts`: `{"scripts":[{"id","name","module","action","args","run_as","machines":[id]}]}`.
- `/events`: `{"t","id"}`, `t`: `machine`, `task`, `approval`, `token`, `script`, `module`.
- `POST /agent-updates`: части `manifest`, `signature`, `binary`. `GET /agent-updates`: список; `GET /agent-updates/{target}/download`: последний подписанный агент для установки вручную (cookie). Обновление машины: `POST /machines/{id}/update`.
- `core.uninstall` и `core.reconfigure` панель шлёт через `POST /tasks`; токену LLM они запрещены.

### Состояния задачи

`awaiting_input` → `pending_approval` → `queued` → `sent` → `running` → `ok | error | cancelled | timeout | lost | expired | denied`.
Вывод хранится до 1 МиБ на поток (остальное отбрасывается с пометкой `truncated`), срок хранения 30 дней.
`ttl_s` по умолчанию 0: офлайн-машина сразу даёт `expired`. Id задач из базы, не повторяются.

## Клиент на своём компьютере

По просьбе владельца от 29.12.2026. Этап 5, после токенов LLM.

- Панель ставится как приложение (web manifest, иконка): отдельное окно и ярлык, та же веб-панель.
- `crates/cli`, бинарник `homectl`: консольный клиент HTTP API для владельца и Claude, без tokio.
  `homectl machines`, `run <машина> <команда>`, `ps`, `ls`, `get`, `put`, `screenshot`, `task <id>`, `cancel <id>`; `--json`.
- Работает токеном LLM и подчиняется его режиму: в `ask` ждёт подтверждения в панели и сообщает об этом. Обхода режимов нет.
- Адрес и токен лежат в `%USERPROFILE%\.homectl\client.json` (доступ только владельцу); токен вводится через stdin, не аргументом, и не печатается.

## Агент

- Потоки: соединение (владеет сокетом), на задачу читатель stdout и писатель stdin модуля. Общение через ограниченные каналы.
- Обновление (protocol.md, разделы 9 и 13). Автозапуск всегда ведёт на `<bin>`. Новая программа `<bin>.new` испытывается
  дочерним процессом прежней (`-trial`); прежняя держит блокировку данных и ведёт `update.json`.
  - Удача: `welcome` за 120 с, затем не меньше 10 с связи и двух ответов сервера на ping (испытуемый шлёт его раз в 5 с).
    Молчание 30 с до принятия это неудача; молчание 3 мин после него: испытуемый завершается, программа запускается обычно.
  - Замена: на Linux один `rename`, на Windows одна транзакция NTFS. Занятый файл ждём до 60 с, прежняя всё это время на месте.
  - Прежняя лежит в `<bin>.old`, пока новая обычным запуском не получит `welcome`. Три запуска без него (кроме остановленных
    системой): четвёртый ставит прежнюю обратно. Это делает сама новая программа первым делом, поэтому поломку до этого
    места не поймает никто.
  - Начало испытания и перезапуск после него ждут конца идущих задач. Через час ожидания новые задачи, кроме `core`,
    получают `update_pending`, через сутки агент уходит, обрывая задачи.
  - Испытание, прерванное три раза (перезагрузкой), считается неудачным.
  - Между процессами строки, первая с обеих сторон `proto 1`. Новый пишет `online`, `pong` (сервер ответил на ping, и после
    `finish` тоже), `offline`, `uninstall`; прежний пишет `finish`; закрытый stdin значит «выйти». Незнакомое пропускается.
    **Слова заморожены**: прежней может быть любая старая версия.
  - **До принятия `config.json`, `agent.key`, `versions.json`, `install.json` и `update.json` менять можно только совместимо:**
    после отката их читает прежняя версия. Новые поля можно, смысл и вид старых нельзя; перевод в новый вид только через выпуск.
  - **Обязательно перед выпуском:** обновить настоящую службу Windows, unit systemd и автозапуск пользователя Windows с прошлого
    выпуска до нового через сервер. Испытание идёт в режиме `-trial` и запуск службой не проверяет.
  - Серверу агент шлёт `error` с кодом `update_refused` (`ref`: `busy`, `waiting` (загружено, ждёт конца задач), `bad_signature`,
    `bad_manifest`, `not_newer`, `too_soon`, `failed_3_times`, `download`, `replace` (файл занят), `not_available`) или
    `update_failed` (`ref`: версия, вернулась прежняя).
- Задачи установленного агента получают переменную `HOMECTL_TASK_OF` (его каталог данных): `-install` и `-uninstall` при ней
  отказываются, иначе остановка агента прервала бы и их; на Linux смотрят ещё и на родителей процесса, их `sudo` не прячет. Отсоединённые программы (`exec.spawn`) её не получают.
- Режимы: `-install`, `-uninstall`, `-status`, `-run` (обычная работа в консоли), `-service` (запуск службой).
  Двойной клик без конфига: установка с запросом строки подключения.

## Тесты

Юнит-тесты в крейтах. Сквозные в `crates/server/tests`: сервер в процессе, агент настоящим бинарником, порты `127.0.0.1:0`,
каталоги временные. Каждый тест независим и укладывается в секунды. Проверка всего: `tools/check.sh`.
