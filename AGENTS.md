# AudioSwap

Программа дублирует системный звук Windows на один Android-телефон в локальной сети. Основная логика написана на Rust. В Android служба и интерфейс используют Kotlin.

## Карта проекта

Запускай команды из корня репозитория. Для обзора начни с таблицы ниже и локального графа Graphify. Для точечного изменения открой соответствующий файл и тест. Граф строится по синтаксису и может пропустить вызов через типаж, JNI или указатель на функцию. Фактическое поведение проверяй по исходникам.

При первом запуске в новой среде установи CLI и навык Codex.

```sh
uv tool install graphifyy==0.9.140
graphify install --platform codex
python3 tools/graphify_map.py
```

Команда `python3 tools/graphify_map.py` обновляет индекс с локальным кэшем. Запусти её при отсутствии `graphify-out/graph.json`, после смены ветки или перед запросом по изменённому коду. В текущей рабочей копии карту также обновляет локальный Git-хук после коммита. Сборка приложения не зависит от Graphify. Карта, отчёт и кэш остаются в игнорируемом каталоге `graphify-out/`. В индекс входят код и связи вызовов. Конфигурацию Gradle, ресурсы Android и инструкции по выпуску открывай отдельно.

```sh
graphify def probe_slack
graphify callers probe_slack
graphify query "Health Queue probe_slack" --budget 450
graphify query "Renderer Bridge render_at" --budget 450
```

В браузере открывай `graphify-out/graph.html`. В `graphify-out/GRAPH_REPORT.md` есть список групп. Дополнительные связи в `tools/graphify_map.py` отмечены как INFERRED. При переименовании функций проверь сообщения о пропавших символах или вызовах.

## Путь звука

| Участок | Точки входа | Что проверять |
|---|---|---|
| Захват Windows | `windows/capture.rs` → `windows/packetizer.rs` | WASAPI loopback, смена устройства, границы 5-мс пакетов |
| Отправка | `src/server.rs` → `src/lib.rs` | Sender, Session, UDP, сопряжение и канал управления TLS |
| Упреждающая коррекция | `src/repair.rs`, `src/repair/{sliding,dual,feedback}.rs` | Encoder, скользящее окно, объём избыточности |
| Повтор и переход на TCP | `src/history.rs`, `src/server/push.rs`, `src/client/push.rs` | Кэш пакетов, порядок PCM, подтверждения |
| Приём | `src/client.rs` | stream, Health, RetryTimes, prepare, Batch. Тут выбираются запросы и транспорт |
| Очередь | `src/audio.rs` → `src/adaptive.rs` | Queue, сроки восстановления, Ring, Adaptive, диагностика |
| Вывод | `src/audio.rs`, `src/audio/bridge.rs`, `src/audio/bridge/`, `src/audio/resample.rs` | Renderer, группы запросов Bluetooth, плавные стыки, дрейф часов |
| Невосстановленные пакеты | `src/audio/conceal.rs`, `src/audio/conceal/predict.rs` | Сглаживание пропусков. Подменённые отсчёты остаются потерями в статистике |
| Журнал диагностики | `src/journal.rs`, `src/journal/{store,report,tests}.rs` | События, снимки, ротация, экспорт ZIP и обмен числовыми показателями. Не записывай в журнал State целиком, звук, IP или данные сопряжения |
| Устройство Android | `src/android.rs`, `src/client/output.rs`, `PlayerService.kt` | JNI, AAudio, смена выхода, аудиофокус, повторное открытие |
| Интерфейс | `windows/desktop.rs`, `MainActivity.kt` | Статус и диагностика. Kotlin находится в `android/app/src/main/java/dev/tvine/audioswap/` |

## Поиск по симптомам

| Что видно в диагностике | С чего начать |
|---|---|
| Растут потери до восстановления, остаток равен нулю | `Encoder::encode`, `Queue::recover`, `Batch::deliver_at`. Проверь отдельно, был ли пропуск на выходе |
| Растут оставшиеся пропуски | `Health::poll`, `Queue::probe_slack`, `Queue::tick`, `Bridge::cover_probe`. Сопоставь время ответа с остатком PCM |
| Опустошается очередь при нулевых потерях | `Renderer::render_at`, `CallbackGroups::observe`, `Ring::remaining`. Сверь частоту и размеры блоков Bluetooth |
| Растут сбои вывода Android | `Stream::poll`, `OutputTuner`, `output::play`. Проверь смену устройства, аудиофокус и остановки AAudio |
| Уже включился TCP | `Health::stalled`, `Health::repeating`, `Flight`, `push::receive_audio`. Счётчики сеанса включают предыдущий участок UDP |

В графе связи `sends_udp`, `sends_repairs` и `sends_tcp` показывают перенос данных между компьютером и телефоном. Связь `feeds_pcm` ведёт от записи в кольцевой буфер к чтению, а `registers` связывает открытие AAudio с обработчиком. Кратчайший путь по общим типам может отличаться от пути звука.

## Проверки

- Сохраняй PCM 48 кГц, стерео, 16 бит, целевой буфер «Авто» 25–65 мс и системную маршрутизацию. В обработчике AAudio избегай блокировок, выделений памяти и сетевых вызовов.
- Базовые проверки выполняются через `cargo fmt --check` и `cargo test --locked --release --lib --bin AudioSwap`.
- Для потерь и Bluetooth начни с `src/client/recovery_tests.rs` и команды `cargo test --locked --release --lib recovery_matrix -- --ignored --nocapture`. Для формы сигнала смотри `src/audio/signal_tests.rs`, `src/audio/bridge.rs` и `src/tests/playout.rs`. Остальные сценарии и команды сборки описаны в `README.md`.
- Версия приложения записана в `Cargo.toml`, `Cargo.lock`, `android/app/build.gradle` и `windows/desktop.rs`. Ключи подписи и локальные данные устройств хранятся вне индекса.
