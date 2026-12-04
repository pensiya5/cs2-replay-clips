<div align="center">

# CS2 Replay Clips

**Кроссплатформенная утилита (GUI + CLI) для нарезки MP4-клипов из WebM/AV1 реплеев CS2**

[![Windows / Linux / macOS](https://img.shields.io/badge/OS-Windows%20%7C%20Linux%20%7C%20macOS-1f6feb?style=flat-square)](#поддержка-платформ)
[![Rust](https://img.shields.io/badge/Rust-1.100%2B-orange?style=flat-square&logo=rust)](Cargo.toml)
[![License: MIT](https://img.shields.io/badge/License-MIT-green?style=flat-square)](LICENSE)

Автоматический поиск смертей по HUD · Интерактивный таймлайн и предпросмотр кадра · Гибкие параметры клипов · Автономная сборка без FFmpeg и Python

</div>

---

## Что умеет

- **Два режима работы** — графический интерфейс (запускается по умолчанию без аргументов) и полный CLI для автоматизации.
- **Автодетектор HUD + ручной режим** — отслеживает исчезновение игроков с командных панелей, сверяет убийцу в киллфиде (`The Subject` и цвета игроков), поддерживает готовые события из JSON и добавление клипов вручную прямо на таймлайне.
- **Интерактивное редактирование до рендера** — визуальный таймлайн с событиями, предпросмотр любого кадра AV1 до кодирования, чекбоксы отбора клипов и ручная подстройка границ `[старт, конец]`.
- **Гибкие параметры и пресеты** — настройка `pre-roll`, `post-roll`, порога склейки, мин./макс. длительности, фильтров по участникам/уверенности, профиля H.264, битрейта, FPS, звука и шаблона имён с сохранением пресетов в JSON.
- **Работает без внешних зависимостей** — декодеры AV1 (`rav1d`), Vorbis (`lewton`), Opus (`opus-decoder`) и Matroska вшиты в бинарник, а кодирование MP4 работает через нативные API или встроенный кодек.

---

## Поддержка платформ

| Платформа | Энкодер по умолчанию (`auto`) | GUI | Примечания |
| :--- | :--- | :--- | :--- |
| **Windows** | Windows Media Foundation (H.264 + AAC) | `eframe` (OpenGL) | Работает «из коробки» без `ffmpeg` |
| **macOS** | `ffmpeg` (если найден) → иначе `OpenH264` + `AudioToolbox` AAC | `eframe` (Cocoa/OpenGL) | Поддержка Intel и Apple Silicon |
| **Linux** | `ffmpeg` (если найден) → иначе `OpenH264` + встроенный Rust AAC-LC | `eframe` (X11 / Wayland) | Диалоги через `xdg-desktop-portal` / `zenity` |

> При использовании `ffmpeg` автоматически выбирается лучший доступный H.264-кодировщик: `libx264`, `h264_videotoolbox`, `libopenh264`, `h264_nvenc` или `h264_vaapi`.

---

## Быстрый старт

### Требования для сборки

- **Rust `1.100`** или новее (`rustup update stable`).
- **Компилятор C/C++** (для сборки `OpenH264` при включённой фиче `builtin-encoder`; на Windows проверено с MinGW-w64 `x86_64-pc-windows-gnu`).
- **NASM** в `PATH` — опционально, только для x86 SIMD в `rav1d` (`asm` включена по умолчанию).

### Сборка из исходников

```bash
# Полная сборка (SIMD + GUI + встроенный энкодер)
cargo build --release --locked

# Сборка без NASM (или на Apple Silicon / ARM)
cargo build --release --locked --no-default-features --features gui,builtin-encoder

# Минимальный headless CLI (без GUI и OpenH264; для Windows MF или системного ffmpeg)
cargo build --release --locked --no-default-features
```

---

## Использование

### 1. Графический интерфейс (GUI)

Запустите бинарный файл без аргументов (или с флагом `--gui`, можно сразу передать путь к видео):

```powershell
# Windows
.\target\release\cs2-replay-clips.exe
```

```bash
# Linux / macOS
./target/release/cs2-replay-clips
```

**Порядок работы в GUI:**
1. Перетащите `.webm`-файл в окно (или выберите через кнопку **«Выбрать WebM…»**) и укажите папку сохранения.
2. Нажмите **«Найти моменты (HUD)»** (или загрузите готовый `events.json`).
3. Выберите пресет или настройте ползунки в правой панели — границы клипов и таймлайн пересчитаются мгновенно.
4. При необходимости кликните по таймлайну/списку для предпросмотра кадра, подправьте `[старт, конец]` или снимите галочки с лишних клипов.
5. Нажмите **«Экспортировать выбранные»**.

### 2. Командная строка (CLI)

Базовый запуск:

```bash
cs2-replay-clips --video "./replay.webm" --save-dir "./clips"
```

Нарезать только фрагмент записи и использовать готовые события из [examples/events.json](examples/events.json):

```bash
cs2-replay-clips \
  --video "./replay.webm" \
  --save-dir "./clips" \
  --start 60 --end 180 \
  --events "./examples/events.json"
```

Пример тонкой настройки клипов (короткие хайлайты 6–12 с, только убийства `The Subject`, профиль `High`, шаблон имени и перезапись):

```bash
cs2-replay-clips \
  --video "./replay.webm" \
  --save-dir "./clips" \
  --pre-roll 4.5 --post-roll 1.5 --merge-gap 3 \
  --min-duration 6 --max-duration 12 \
  --filter subject-kills \
  --profile high \
  --template "{video}_{n:03}_{t}" \
  --overwrite
```

<details>
<summary><b>Полный справочник CLI-флагов</b></summary>

| Флаг | По умолчанию | Описание |
| :--- | :--- | :--- |
| `--video FILE.webm` | — | Входной файл WebM/Matroska (AV1) |
| `--save-dir DIR` | — | Папка для MP4-клипов и `episodes.json` |
| `--events FILE.json` | авто-HUD | Готовый JSON-массив событий (`[{"t": 30.0}, ...]`) |
| `--start SEC` / `--end SEC` | `0` / конец | Границы отрезка анализа в секундах |
| `--gui` | — | Открыть GUI (можно вместе с `--video` и `--save-dir`) |
| `--pre-roll SEC` | `10` | Секунд до события |
| `--post-roll SEC` | `2` | Секунд после события |
| `--merge-gap SEC` | `5` | Макс. пауза между событиями для склейки в один клип |
| `--no-merge` | `false` | Не склеивать соседние события |
| `--min-duration SEC` | `12` | Минимальная длина клипа (с добором с другой стороны у края) |
| `--max-duration SEC` | `20` | Максимальная длина склеенного клипа |
| `--no-clamp` | `false` | Разрешить добор `pre/post-roll` за пределы `--start`/`--end` |
| `--sample-fps FPS` | `2` | Частота сканирования HUD (`0.5..=30`) |
| `--confirm-sec SEC` | `0.4` | Задержка подтверждения исчезновения игрока |
| `--filter MODE` | `all` | `all`, `subject`, `subject-kills`, `subject-deaths`, `left`, `right` |
| `--min-confidence VAL` | `0.0` | Порог уверенности детектора (`0.0..=1.0`) |
| `--encoder BACKEND` | `auto` | `auto`, `ffmpeg`, `builtin`, `mf` (только Windows) |
| `--ffmpeg PATH` | из `PATH` | Явный путь к бинарнику `ffmpeg` |
| `--profile PROFILE` | `main` | Профиль H.264: `baseline`, `main`, `high` |
| `--video-bitrate KBPS` | авто | Видеобитрейт в кбит/с |
| `--fps FPS` | исходный | Целевой FPS выходных клипов (`1..=240`) |
| `--no-audio` | `false` | Экспортировать видео без звуковой дорожки |
| `--audio-bitrate KBPS` | `128` | Битрейт AAC в кбит/с (`32..=512`) |
| `--audio-track INDEX` | `0` | Индекс аудиодорожки (с `0`) |
| `--template PATTERN` | `episode_{n:03}` | Шаблон имени (`{n}`, `{n:03}`, `{video}`, `{t}`, `{victim}`, `{killer}`) |
| `--overwrite` / `--skip-existing` | дописывать номер | Политика при совпадении имён файлов |
| `--no-manifest` | `false` | Не сохранять `episodes.json` |
| `-h`, `--help` / `-V`, `--version` | — | Справка и версия |

</details>

---

## Как формируются клипы

1. Детектор читает верхнюю четверть кадра (по умолчанию на `2 FPS`) и калибруется по командным панелям HUD (поддерживается появление HUD в любой точке выбранного отрезка).
2. При исчезновении игрока и подтверждении через `confirm-sec` фиксируется событие смерти, а по киллфиду определяется убийца (`killer`) и его сторона (`killer_side`).
3. Вокруг события откладывается `pre-roll` до и `post-roll` после. Соседние события с интервалом `<= merge-gap` объединяются, пока окно укладывается в `max-duration`.
4. У края диапазона окно сдвигается внутрь так, чтобы выдержать `min-duration` (если весь выбранный отрезок не короче).

---

## Поддерживаемые форматы

- **Вход**: WebM/Matroska с 8-битным видео `AV1` (`V_AV1`, 4:2:0) и чётными размерами кадра (поддерживаются в том числе потоковые файлы без поля `Duration` в заголовке). Звук может отсутствовать; поддерживаются `Vorbis` и `Opus` (моно/стерео, 44.1 или 48 кГц).
- **Выход**: MP4 (`H.264` + `AAC-LC`) и манифест `episodes.json` с границами и событиями.
- **Ограничение автопоиска HUD**: встроенный OCR-детектор рассчитан на раскладку HUD реплеев Valve (`AI-VACNet`: `Blue`, `Yellow`, `Purple`, `Orange`, `Green`, `The Subject`). Для записей с обычными никами или скрытым HUD используйте `--events` или ручные клипы в GUI.

---

## Тестирование и CI

```bash
# Полный прогон тестов
cargo test --locked --release

# Форматирование и линтер
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
```

В [GitHub Actions](.github/workflows/ci.yml) настроена кроссплатформенная сборка и прогон тестов на `windows-latest`, `ubuntu-latest` и `macos-latest`.

Исходный код выделен из `AI-VACNet`. Лицензия: [MIT](LICENSE).
