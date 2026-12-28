# Установка и обслуживание

Для владельца. Команды с пометкой «ПК» выполняются в PowerShell на основном компьютере, «VPS» после `ssh vps`.
В примерах домены `panel.fedorenko.tech` и `node.fedorenko.tech`; для другого сервера замените их в обоих файлах из `deploy/`.

**Чего ещё нет:**

- Установки агента с автозапуском (двойной клик, `-install`): пока он работает, только если запущен вручную.
- Обновления агента с сервера.
- Доступа для ассистента (этап 4: токены, подтверждения, сценарии). До него не работает и консольный `homectl`.
- Смены пароля и TOTP: потеряли их, потеряли вход в панель.

Порядок с нуля: ключ подписи → выпуск → сервер → машины → модули.

## 1. Ключ подписи (один раз)

Агент и сервер доверяют только модулям, подписанным этим ключом. Он лежит на основном компьютере
и никогда не копируется на VPS и в репозиторий.

ПК:

```powershell
wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/release.sh --tool
cd ~\.homectl
.\homectl-sign.exe keygen --out sign.key
```

Программа дважды спросит пароль, от 12 символов. Напечатанная строка это открытая часть ключа, она не секрет.

**Сразу сделайте копию** `sign.key` на флешку, а пароль запишите в менеджер паролей. Потеряете то или другое:
придётся создать новый ключ, заново выпустить всё и вручную заменить агент на каждой машине.

## 2. Выпуск

ПК:

```powershell
wsl -d Ubuntu -- bash /mnt/e/claude/homectl/tools/release.sh /mnt/c/homectl-release
```

Пароль ключа спрашивается один раз. Сборка берёт последний коммит, незакоммиченные правки в неё не попадают.
Получится:

```
C:\homectl-release\
  COMMIT                     из какого коммита собрано
  linux\   homectl-server, homectl-agent, homectl, modules\
  windows\ homectl-server.exe, homectl-agent.exe, homectl.exe, modules\
```

В сервер и агент вшита открытая часть ключа, поэтому берите их из одного выпуска. Сборки `dist.sh` подписаны
тестовым ключом и с этими не совместимы.

Меняли модуль, поднимите `version` в его `Cargo.toml`: другую программу под старой версией сервер не примет.

## 3. Сервер, первый запуск

### Программа и служба

ПК:

```powershell
scp C:\homectl-release\linux\homectl-server vps:/tmp/
scp E:\claude\homectl\deploy\homectl.service E:\claude\homectl\deploy\nginx-homectl.conf vps:/tmp/
```

VPS:

```bash
sudo useradd --system --home-dir /var/lib/homectl --shell /usr/sbin/nologin homectl
sudo install -d -o homectl -g homectl -m 700 /var/lib/homectl
sudo install -D -m 755 /tmp/homectl-server /opt/homectl/homectl-server
sudo install -m 644 /tmp/homectl.service /etc/systemd/system/homectl.service
```

### Пароль и TOTP

Пароль от 12 символов. Так он не появится ни на экране, ни в истории команд:

```bash
read -rsp 'Пароль панели: ' P; echo
printf '%s\n' "$P" | sudo -u homectl /opt/homectl/homectl-server init --data /var/lib/homectl; unset P
```

Программа один раз покажет секрет TOTP. Сразу внесите его в приложение с кодами (Google Authenticator, Aegis
и подобные) и в менеджер паролей, затем очистите экран: `clear`.

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now homectl
systemctl status homectl
```

### Домены и nginx

У обоих доменов должна быть запись A на адрес VPS. Настройка из `deploy/` ждёт готовый сертификат, поэтому сначала он:

```bash
sudo certbot certonly --nginx -d panel.fedorenko.tech -d node.fedorenko.tech
sudo cp /tmp/nginx-homectl.conf /etc/nginx/sites-available/homectl
sudo ln -s /etc/nginx/sites-available/homectl /etc/nginx/sites-enabled/homectl
sudo nginx -t && sudo systemctl reload nginx
```

Если `nginx -t` ругается, `reload` не выполнится, и остальные сайты продолжат работать как были.
Откройте `https://panel.fedorenko.tech` и войдите.

Если пишете настройку прокси сами, в ней нужны:

- проброс `Upgrade` для обоих доменов;
- тело запроса не меньше 4 МиБ, для загрузки модулей 65 МиБ;
- таймаут тишины больше 70 секунд;
- `X-Forwarded-For`, который прокси ставит заново: по нему считаются неудачные входы.

### Если вместо nginx Caddy

Для сервера, где 443 ещё никем не занят. На нынешнем VPS там nginx с другими сайтами, Caddy туда не ставьте.
Весь `/etc/caddy/Caddyfile`:

```
panel.fedorenko.tech {
	reverse_proxy 127.0.0.1:7080
}
node.fedorenko.tech {
	handle /agent {
		reverse_proxy 127.0.0.1:7081
	}
	handle {
		respond 404
	}
}
```

Сертификаты, `Upgrade` и `X-Forwarded-For` он берёт на себя. Если перед Caddy стоит ещё один прокси, адрес клиента
будет адресом этого прокси.

### Панель только через SSH

Панель можно вообще не открывать в интернет: тогда войти в неё сможет лишь тот, у кого есть ключ SSH. Агентам
по-прежнему нужен открытый `node.`.

1. В `/etc/systemd/system/homectl.service` замените `--public-panel-url https://panel.fedorenko.tech`
   на `--public-panel-url http://127.0.0.1:7080`.
2. Удалите из настройки nginx блок `server` с портом 443 и `panel.fedorenko.tech`. Сертификат не трогайте, им пользуется `node.`.
3. `sudo systemctl daemon-reload && sudo systemctl restart homectl && sudo nginx -t && sudo systemctl reload nginx`

Дальше на ПК держите открытым окно с `ssh -N -L 7080:127.0.0.1:7080 vps` и заходите на `http://127.0.0.1:7080`
(именно так, не `localhost`). С телефона понадобится приложение с туннелями SSH.

## 4. Добавить машину

1. В панели: «Машины» → «Добавить машину», введите имя. Строка подключения действует один раз и 15 минут.
   Это секрет: с ней в вашу сеть войдёт чужой компьютер.
2. Перенесите на машину `homectl-agent.exe` (для Linux `homectl-agent`) и сохраните строку рядом в `connect.txt`.
3. Запустите:

   ```powershell
   .\homectl-agent.exe -run --connect-file connect.txt
   ```

   ```bash
   chmod +x homectl-agent && ./homectl-agent -run --connect-file connect.txt
   ```

4. Когда в панели появится «Подключилась», удалите `connect.txt`. В следующий раз хватит `homectl-agent -run`.

Подсказка в панели про двойной щелчок и `-install` относится к будущей установке. Пока агент живёт, только пока открыто его окно.
Проверить его на самой машине: `homectl-agent -status`.

Без панели строку выдаёт и сам сервер, VPS:

```bash
sudo -u homectl /opt/homectl/homectl-server enroll --data /var/lib/homectl --name Ноутбук
```

Машину украли или продали: страница машины → «Сведения» → «Отозвать доступ». Её ключ больше никогда не примут.

## 5. Модули

1. В панели: «Модули» → «Загрузить модуль». Из папки `modules\ИМЯ` выпуска выберите `manifest.json`, `manifest.sig`
   и саму программу. Для Windows и Linux это разные файлы, загрузите оба набора.
2. На странице машины: «Модули» → «Поставить».

Пометка «без подписи» на своём модуле означает, что сервер и модуль из разных выпусков.

## 6. Обновить сервер

Сначала копия (раздел 7): новая версия может перестроить базу, и старая программа её уже не откроет.

ПК: `scp C:\homectl-release\linux\homectl-server vps:/tmp/`

VPS:

```bash
sudo cp /opt/homectl/homectl-server /opt/homectl/homectl-server.old
sudo install -m 755 /tmp/homectl-server /opt/homectl/homectl-server
sudo systemctl restart homectl
systemctl status homectl
```

Агенты переподключатся сами. Задачи, которые выполнялись в этот момент, могут прерваться.
Не запустился: причина в `sudo journalctl -u homectl -n 50`. Чтобы вернуться, остановите службу, верните
`homectl-server.old` на место и восстановите копию.

## 7. Резервная копия

Главное лежит в `/var/lib/homectl`: `server.key`, база `homectl.db` и модули в `packages/`. **Без `server.key` придётся
заново подключать все машины.** Файлы задач (`artifacts`, `inputs`) временные, их не копируем.

VPS, служба остановится на несколько секунд:

```bash
sudo systemctl stop homectl
(umask 077; sudo tar cz -C /var/lib/homectl --exclude=./artifacts --exclude=./inputs . > ~/homectl-backup.tgz)
sudo systemctl start homectl
```

ПК: `scp vps:homectl-backup.tgz .`, затем сотрите файл на сервере: `ssh vps rm homectl-backup.tgz`.
**В копии ключ сервера и секрет TOTP**, храните её как пароль: в зашифрованном архиве или на своей флешке.

Восстановить: `scp homectl-backup.tgz vps:`, затем на VPS:

```bash
sudo systemctl stop homectl
sudo mv /var/lib/homectl /var/lib/homectl.bad
sudo install -d -o homectl -g homectl -m 700 /var/lib/homectl
sudo tar xzf ~/homectl-backup.tgz -C /var/lib/homectl
sudo chown -R homectl:homectl /var/lib/homectl
sudo systemctl start homectl
```

Когда всё заработает, удалите `/var/lib/homectl.bad` и копию на сервере.

## 8. Предупреждения Windows

Программы собраны дома, и Windows их не знает. Это ожидаемо.

- **«Windows защитила ваш компьютер» (SmartScreen).** «Подробнее» → «Выполнить в любом случае». Или заранее: свойства файла →
  «Разблокировать». Если файл попал на машину через `scp` или флешку, предупреждения обычно нет.
- **Защитник удалил файл.** «Безопасность Windows» → «Защита от вирусов и угроз» → «Журнал защиты» → нужная запись →
  «Разрешить на устройстве». Делайте так только с файлом из своего выпуска. Защитник целиком не отключайте и не добавляйте
  в исключения папку «Загрузки».
- **Ложное срабатывание** можно отправить на проверку: https://www.microsoft.com/wdsi/filesubmission

### Свой сертификат (по желанию)

С ним в свойствах файла и в запросе прав видно ваше имя вместо «Неизвестный издатель». SmartScreen он убирает не всегда:
тот смотрит на известность файла.

ПК, один раз:

```powershell
$c = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=homectl" -CertStoreLocation Cert:\CurrentUser\My -KeyExportPolicy NonExportable -NotAfter (Get-Date).AddYears(10)
Export-Certificate -Cert $c -FilePath C:\homectl-release\homectl.cer
```

После каждого выпуска:

```powershell
$c = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert | Where-Object Subject -eq "CN=homectl"
Set-AuthenticodeSignature C:\homectl-release\windows\homectl-agent.exe -Certificate $c
```

**Подписывайте так только `homectl-agent.exe`.** Эта подпись меняет файл, а у модулей он сверяется с манифестом: подписанный модуль перестанет запускаться.

На каждой машине, PowerShell от администратора:

```powershell
Import-Certificate homectl.cer -CertStoreLocation Cert:\LocalMachine\Root
Import-Certificate homectl.cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher
```

После этого машина верит всему, что подписано этим сертификатом, поэтому закрытая часть не должна покидать основной ПК.

## 9. Разбудить компьютер

Кнопка «Разбудить» работает, если в той же домашней сети есть другая включённая машина с агентом: она и шлёт сигнал.
На спящем компьютере один раз включите:

- в BIOS/UEFI: Wake on LAN (бывает «Power On By PCI-E»);
- в Windows: диспетчер устройств → сетевая карта → «Управление электропитанием» → разрешить выводить из ждущего режима, лучше только «магическим пакетом»;
- если не просыпается после выключения: «Электропитание» → «Действия кнопок питания» → снять «Быстрый запуск».

Надёжно это работает по кабелю, по Wi-Fi редко.

### Через роутер, когда дома всё выключено

Роутер включён всегда, и многие умеют будить сами (Keenetic, ASUS, MikroTik, OpenWrt).

1. Закрепите за компьютером постоянный адрес в настройках DHCP и запишите его MAC.
2. Найдите в роутере «Wake on LAN» или кнопку включения у устройства и проверьте из дома.
3. Снаружи заходите через VPN роутера или его фирменное приложение.

Не открывайте наружу страницу роутера и не пробрасывайте порт 9: будить ваш компьютер сможет кто угодно.
