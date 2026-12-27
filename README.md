# TimetableBot

Расписание АГЗ МЧС в Telegram, VK, Discord и по электронной почте.
Бот импортирует CSV, показывает занятия и нагрузку, уведомляет об изменениях,
формирует Excel и публикует подписные календари iCalendar.

## Проверка без рассылок

Для Linux нужны стабильный Rust, компилятор C, pkg-config, заголовки OpenSSL
и iconv. Из корня репозитория выполните

```sh
cargo test --locked --all-targets
cargo build --locked --release
export TIMETABLE_DATA_DIR="$(mktemp -d)"
iconv -f UTF-8 -t WINDOWS-1251 integration/lessons.csv > "$TIMETABLE_DATA_DIR/input.csv"
target/release/timetablebot import example 6 "$TIMETABLE_DATA_DIR/input.csv"
target/release/timetablebot week group А101 current 2024-02-07
```

Команда `serve` запускает реальные адаптеры. Перед запуском изучите
[архитектуру и настройки](ARCHITECTURE.md), [инструкции для Nomad](ops/README.md)
и [статус перехода](MIGRATION.md).

## Пользователям

Сайт с инструкцией: https://nicarex.github.io/timetablebot-site/

Контакты для связи:
Email: my.profile.protect@gmail.com
VK: @nicarex

Для АГЗ МЧС
