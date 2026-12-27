# TimetableBot

- Работай в `rewrite/rust`. Сначала проверь `git status -sb`, прочитай MIGRATION.md и нужные разделы ARCHITECTURE.md.
- Сохраняй пользовательские ответы. Используй синтетические данные или обезличенные снимки. Не включай рабочие токены, пользовательские базы и реальные рассылки в тесты.
- Работай последовательно, без субагентов. Отвечай кратко по-русски. Показывай изменения, результаты проверок и блокеры.
- Перед завершением проверь diff, `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked --all-targets`. При доступном Docker проверь образ через `GITHUB_SHA=$(git rev-parse HEAD) bash .github/check-image.sh`.
- Архитектурные изменения фиксируй в ARCHITECTURE.md. Изменения эксплуатации отражай в ops/README.md. Ветка разработки не публикует production-образ.
