# Эксплуатация Rust

Запускайте один экземпляр задания timebot-rust. На хосте службы календарей
используют тот же бинарный файл с подкомандами ops. Соберите его на совместимой
Linux-системе через `cargo build --locked --release`. Нужны библиотека OpenSSL,
корневые сертификаты, coreutils, для доступа к Nomad его CLI, для внешней
машины клиент OpenSSH.

## Ошибка почтового импорта

При событии `schedule_import` с `result=failed` проверьте непрочитанное
письмо с ярлыком `CSV files` и указанным UID. Остальные выгрузки продолжают
обрабатываться. До получения следующей корректной выгрузки бот повторяет
импорт каждую минуту. Исправленную полную выгрузку отправляйте новым письмом
с новым Message-ID. После обработки более свежей выгрузки старое письмо
остаётся непрочитанным для проверки и больше не импортируется.

При смене ящика, сбросе UIDVALIDITY или откате к версии без csv_inbox
сначала снимите ярлык `CSV files` с устаревших непрочитанных выгрузок.
В новой области UID сохранённая граница не действует.

## Подготовка Nomad

На единственном клиенте с данными в ЦОД home добавьте в существующий блок
client метаданные и сеть. Убедитесь, что порт 18447 свободен и Docker driver
разрешает bind mount. Проверьте конфигурацию клиента перед перезапуском.

```hcl
client {
  meta {
    timebot_data = "true"
  }
  host_network "loopback" {
    cidr = "127.0.0.1/32"
  }
}
```

Создайте /opt/nomad/timebot-rust/data для UID/GID 10001 с правами 0700.
Подготовьте мигрированную базу Rust и начальный снимок расписания. Не кладите
сюда базы Python. В защищённой переменной Nomad `nomad/jobs/timebot-rust`
задайте строки tg_token, vk_group_id, vk_group_token, discord_token,
imap_server, smtp_server, mail_username, mail_password и csv_label_file_count.
В режиме Gmail укажите imap.gmail.com, smtp.gmail.com и ожидаемое количество
CSV одного письма. На момент проверки было три файла.
Проверьте доступ workload identity к переменной и клиента к GHCR.

Задайте IMAGE по ссылке из GitHub Release. Команды подготовки из корня проекта

```sh
nomad job validate -var "image=$IMAGE" ops/rust.nomad.hcl
nomad job plan -var "image=$IMAGE" ops/rust.nomad.hcl
```

Проверьте раздел Scheduler dry-run. Успешная валидация не гарантирует
размещение. Сверьте резервы через `nomad node status -self` на клиенте.
Перед обновлением запишите предыдущий digest, номер стабильной версии job,
версию схемы и сделайте внеочередную проверенную копию. Только при переключении
после остановки старых обработчиков и сверки данных примените план с индексом
из plan через `nomad job run -check-index "$INDEX" -var "image=$IMAGE" ops/rust.nomad.hcl`.
Проверьте `nomad job status timebot-rust`, `nomad job deployments timebot-rust`
и на клиенте `curl -fsS http://127.0.0.1:18447/ready`.

Один экземпляр, без canary. Автооткат Nomad возвращает предыдущую стабильную
спецификацию, если она есть. Допускаются только обновления с совместимой
схемой и форматом очереди. При несовместимой миграции остановите обновление
до разработки отдельного плана восстановления. Первая установка не имеет
стабильной версии Rust для автоотката.

## Внешний узел

Установите проверенный бинарный файл как /opt/timebot/timetablebot
на обеих машинах вне каталогов, доступных на запись боту.
На клиенте Nomad выделите отдельную учётную запись с доступом на
чтение каталога данных, SQLite и её WAL/SHM, правом запуска nomad из PATH и
правом чтения job и deployments. Используйте отдельный токен мониторинга
без прав управления кластером. При ACL задайте NOMAD_ADDR и NOMAD_TOKEN
через защищённый файл окружения в серверной обёртке. Не передавайте их по SSH.
В authorized_keys ограничьте отдельный ключ внешнего узла

```text
restrict,command="/opt/timebot/timetablebot ops agent" ssh-ed25519 PUBLIC_KEY
```

Агент принимает только status и snapshot. Проверьте ключ хоста независимо
и закрепите в known_hosts. На внешнем узле задайте в ssh_config алиас
timebot-backup с HostName клиента, User, IdentityFile и IdentitiesOnly yes.
Проверьте `ssh timebot-backup status`. Архив /srv/timebot на внешнем узле
должен быть приватным, на шифрованном диске с контролем места. Файлы содержат
профили и тексты уведомлений. Для агента нужно свободное место во временном
каталоге под полную копию. SSH передаёт файл через stdout без оболочки на
стороне приложения. Доступ с клиента к архиву не требуется.

Для мониторинга задайте во внешнем защищённом окружении SMTP_HOST,
MAIL_USERNAME, MAIL_PASSWORD, ALERT_TO для отдельной почты (TLS, порт 465).
Запустите первую копию и проверку вручную. Пример crontab внешнего пользователя
с тем же окружением (секреты храните вне crontab)

```cron
15 2 * * * flock -n /srv/timebot/backup.lock /opt/timebot/timetablebot ops backup /srv/timebot
* * * * * flock -n /srv/timebot/monitor.lock /opt/timebot/timetablebot ops monitor /srv/timebot
```

Контролируйте коды выхода cron и сам внешний узел независимо. Оповещения
отправляются при изменении состояния, повтор после ошибки SMTP происходит
при следующей проверке. Пороги по умолчанию — 5 минут недоступности, 10 суток
без изменения расписания, 26 часов без копии. Одинаковый CSV не создаёт
новой версии. При первом запуске учитываются все доступные failed deployments,
далее только новые ID, включая сбои с последующим успешным откатом.
Ручное удаление старых копий выполняйте по политике хранения, сохраняя
проверенные точки восстановления перед обновлениями.

## Восстановление и откат

Регулярно повторяйте проверку на изолированной машине с последним и предыдущим
образами по digest. Укажите BACKUP, PREVIOUS_IMAGE и новый путь RESTORED.
Родительский каталог должен существовать. Команды выполняются с правами
на смену владельца только в новом каталоге.

```sh
/opt/timebot/timetablebot ops restore "$BACKUP" "$RESTORED"
chown -R 10001:10001 "$RESTORED"
docker run --rm --network none -v "$RESTORED:/data" "$PREVIOUS_IMAGE"
docker run --rm --network none -v "$RESTORED:/data" "$PREVIOUS_IMAGE" queue status
```

Сверьте контрольный ответ week, число профилей, подписок, квитанций и состояния
очереди. Не запускайте serve на проверочной базе. При исправной базе откатите
только совместимый job через `nomad job revert timebot-rust "$STABLE_VERSION"`
и перепроверьте готовность. При повреждении остановите job, дождитесь остановки
всех писателей, сохраните исходный каталог целиком и перенесите проверенный
каталог на его место на том же диске. Никогда не смешивайте файлы разных
снимков. Восстановление теряет изменения после копии. Перед запуском разберите
повторные импорты и задания pending/leased, которые уже могли уйти адресатам.
Для аварийного возврата профилей остановите писателей. Команда
`/opt/timebot/timetablebot ops rollback BASELINE RUST_DB NEW_DIR` создаёт
user_settings.db в новом каталоге из нормализованной исходной базы и
проверенного снимка Rust. При pending, leased или failed сначала разберите
очередь. Проверьте подписки и отдельно синхронизируйте CSV и реестр календарей.

## Календари

Остановите таймер и сокет, дождитесь завершения активных служб. Сохраните
предыдущие юниты, инструменты и резервную копию каталога
/opt/nomad/timebot-rust. Из этого каталога службы читают data/timetablebot.db,
source/calendars_list.db, published с последними файлами и ops/calendar-version.
Сверьте номер версии с опубликованным расписанием. Службам нужны права записи
в source, published, logs и ops. Реестр и файлы публикации должны оставаться
за пределами доступного боту каталога data.

Проверьте пути TLS в обоих юнитах. Для публикации сохраните /root/nomad-token
с правами 0600 и переменную Nomad nomad/jobs/timebot с ключом github_token.
Секреты остаются на хосте. Состояние ops/state должно быть live для обработки
запросов и публикации. Пробный запуск refresh без --publish проверяет реестр
и формирует изменённые календари без обращения к GitHub.

```sh
install -D -m 0755 target/release/timetablebot /opt/timebot/timetablebot
/opt/timebot/timetablebot ops refresh
install -m 0644 ops/timebot-calendars.* ops/timebot-links* /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now timebot-links.socket timebot-calendars.timer
```

Сокет доступен UID 10001. При первом запросе ops links публикует только
недостающие адреса из подписок. Таймер каждые пять минут запускает
ops refresh --publish. Обе команды используют ops/calendar.lock.
В ops/calendar-pending.json хранится незавершённая публикация. При сбое
следующий запуск сверит её с GitHub и повторит запись. При конфликте сравните
журнал, published и ветку main репозитория календарей до вмешательства.
Перед откатом остановите таймер и сокет, завершите незаконченные операции,
верните предыдущие юниты и инструменты, выполните daemon-reload и вновь
запустите сокет и таймер.

### Vector и Graylog

Храните logs рядом с ops с правами 0700. Смонтируйте только этот каталог
в Vector как /timebot-logs:ro. Для bot.stderr.* и /timebot-logs/calendar.jsonl
используйте отдельный источник file с read_from = "beginning", исключив
bot.stderr.* из общего источника. Подключите оба к remap. Для журналов Nomad
извлекайте alloc_id из пути. Для calendar.jsonl этот шаг нужно пропустить.
После назначения host и short_message добавьте [преобразование](timetablebot.vrl).
Оно переносит в GELF только перечисленные поля. Значение changed передаётся строкой.
Проверьте конфигурацию vector validate до замены задания и сохраните его
предыдущую версию. GELF по UDP не подтверждает индексацию на сервере.

Пример поиска в Graylog — `service:timetablebot AND event:message_received`.
Фильтруйте по platform, user_id, chat_id или command. Текст хранится в
message_text. Входящие сообщения содержат персональные данные.

### Jaeger и OpenTelemetry

На узле с 7482 МиБ Nomad резервирует 4096 МиБ для бота, 1024 для Vector и
2362 для Jaeger. При изменении объёма памяти пересчитайте резерв. Каталог
Badger должен принадлежать UID/GID 10001. Хранение трасс рассчитано на
168 часов. Это срок хранения, размер каталога контролируйте отдельно.

1. Установите новый бинарный файл календарей и оба service-файла. Выполните
   `systemctl daemon-reload`. Служба links должна понимать W3C-контекст до
   включения экспорта у бота. При возврате версии сначала откатите бот.
2. Обновите remap Vector из timetablebot.vrl и проверьте vector validate.
3. Обновите задание бота с новым лимитом RAM. Установите каталог командой
   `install -d -o 10001 -g 10001 -m 0700 /opt/nomad/timebot-jaeger`.
   Проверьте `nomad job plan ops/jaeger.nomad.hcl` и запустите
   `nomad job run ops/jaeger.nomad.hcl`. Перед возвратом к резерву бота
   6144 МиБ остановите задание timebot-jaeger.
4. Проверьте `curl -fsS http://nomad.shutdown.su:16686/api/v3/services`.
   Откройте http://nomad.shutdown.su:16686 и выберите timetablebot.
   Интерфейс и API чтения доступны на 0.0.0.0:16686 без авторизации и TLS.
   Ограничьте входящий TCP/16686 доверенными адресами на сетевом экране.
   В Graylog используйте `service:timetablebot AND _exists_:trace_id`.
   Поле jaeger_url новых записей ведёт прямо к трассе.

OTLP/HTTP принимает запросы на http://127.0.0.1:4318/v1/traces. Для
отключения экспорта задайте пустой OTEL_EXPORTER_OTLP_TRACES_ENDPOINT
или уберите переменную. При недоступности приёмника и переполнении
ограниченной очереди возможна потеря трасс. Повторных отправок команд
пользователей из-за этого не происходит.

### Проверка трассировок

В Jaeger для сервиса timetablebot проверьте операции по отдельности.

| Операция | Что проверять |
| --- | --- |
| bot.startup | Открытие SQLite, восстановление снимка и проверку готовности |
| telegram.request, vk.request, discord.request | dispatch.wait_ms, command.parse, reply.attempt, http.request, интервалы повторов |
| email.request, schedule.import | imap.fetch, smtp.send или csv.parse, schedule.diff, notifications.enqueue, imap.ack |
| notification.deliver | schedule_version, delivery_id, attempt, result и queue.overdue_ms |
| calendar.lookup, calendar.refresh | calendar.lock, calendar.prepare, github.api, calendar.commit |
| ops.request | Проверки мониторинга и резервные копии |

Для существующей локальной службы timebot-backup.service со скриптом
/opt/nomad/timebot-rust/ops/backup.sh установите новый бинарный файл и
скопируйте timebot-backup-otel.conf в
/etc/systemd/system/timebot-backup.service.d/otel.conf. После
`systemctl daemon-reload` проверьте завершение службы, обе копии и
операцию backup.local. Она измеряет запуск скрипта целиком, код завершения
определяет результат. Таймер, права и скрипт остаются прежними. До возврата
предыдущего бинарного файла удалите этот drop-in и перечитайте юниты.
