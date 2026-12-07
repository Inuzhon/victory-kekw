# Разбиение исходников victory-src: инвентаризация и план

Статус: **черновик к обсуждению**, код не менялся. Дата: 2026-12-07.

Цель: production-файлы не должны быть свалкой; внутренние тесты не должны жить в
основных файлах; у каждого крейта — предсказуемое место для тестов.

---

## 0. Ход выполнения (обновлено 2026-12-07, ветка `refactor/source-layout`)

Сделано:

- Текущая работа закоммичена четырьмя логическими коммитами; создан worktree
  `victory-src-layout` на ветке `refactor/source-layout`.
- **Тесты вынесены полностью**: 284 файла, все `#[cfg(test)] mod … { }` в `src/`
  стали файлами-соседями. baseline 2 790 тестов, сейчас 2 799 (7 новых
  интеграционных, 2 у `xtask`), имена совпадают.
- По схеме B добавлены интеграционные тесты: `victory-formats` (texture, bcpack),
  `victory-pipeline` (cache), `victory-pe` (синтетический PE64),
  `victory-game` (SGD5), `victory-shader` (GFX10 decode). 14 тестов, все зелёные.
- **P0 разбит**: `host.rs` 20 933 → 760, `lower.rs` 15 166 → 160,
  `descriptor/host.rs` 13 169 → 365, `shadow.rs` 12 182 → 398,
  `draw.rs` 10 467 → 728.
- **P1 начат**: `rayquery.rs` 7 590 → 119, `resource.rs` 6 477 → 321,
  `watch.rs` 4 914 → 599, `gameinput.rs` 4 696 → 175, `xmem.rs` 4 295 → 547,
  `hwrt.rs` 4 452 → 252, `list.rs` 4 330 → 290,
  `streamline.rs` 3 583 → 134.
- Гейты на момент записи: `cargo test --workspace --locked` (без медленных
  `valu_tests` и известного флейка `two_clients_meet_through_one_host`) зелёный;
  оба clippy-гейта (`--all-targets` и `--all-features`) зелёные;
  `cargo xtask policy` зелёный; `cargo xtask layout` показывает
  **174 файла ≥600 и 115 файлов >800** (часть из них — новые файлы, созданные
  самим разбиением: их надо делить второй раз).

Осталось (следующая сессия начинает отсюда):

1. Доразбить 115 файлов >800. Крупнейшие: `shader/emit/bitcode/opt.rs` 3 878,
   `gpu/replay/play.rs` 3 654, `gpu/streamline.rs` 3 583,
   `gpu/descriptor/host/heap.rs` 3 345, `gpu/texture.rs` 3 343,
   `gpu/descriptor.rs` 3 109, `hle/modules/dstorage.rs` 3 099,
   `shader/resource.rs` 2 945. Часть из них — новые файлы, созданные этим
   разбиением (heap, views, valu, mesh): их надо делить второй раз.
2. Довести P2 (600–800) и включить `cargo xtask layout --check` в CI.
3. Обновить `AGENTS.md` (3 003 `#[test]`, 28 тестовых файлов — устарело) и
   ссылки `file.rs:NNNN` в `docs/` (170 из них в `unified-memory-audit.md`).

Проверенная процедура разбиения (использована для P0/P1):

- методы — `move-methods2.cs`: переносит методы одного `impl` в файл-ребёнок,
  ставит `pub(super)`; заголовок `impl …` задаётся явно (включая лайфтаймы).
- свободные функции — `move-items.cs` по именам/диапазонам строк; типы — тем же
  инструментом, поля делает `pub-fields.cs`, `const _` не трогать.
- типы лучше оставлять в родителе: дети видят приватные поля; если типы всё же
  уезжают, поля получают `pub(super)`, а `pub(crate)`-функции требуют
  `pub(crate)` у типов-аргументов.
- `#[cfg(test)] impl` и `#[cfg(feature)] impl` при переносе методов теряют
  гейт: проверять `rg -n -B2 '^impl'` и вешать атрибут на методы.
- файлы, подключённые через `#[path]`, имеют детей в каталоге самого файла, а не
  `<stem>/`; их тестовые модули переименовываются (`*_tests`), иначе конфликт.
- после переноса `super::` в детях на уровень выше: `super::` → `super::super::`
  (кроме `use super::*`), а глоб-реэкспорты `pub use` нужны там, где элементы
  входят в публичный API крейта.

---


## 1. Коротко

- **461** файл `.rs`, **451 711** строк (без `target/`).
- **173** файла длиннее 600 строк (37 %); **112** — длиннее 1 000; **51** — длиннее
  2 000; **14** — длиннее 5 000; **5** — длиннее 10 000.
- Внутри `src/` лежит **≈103 тыс. строк тестов** (≈400 блоков `mod …tests`), при этом
  **28** тестовых файлов уже вынесено (24 450 строк) — то есть правильная схема в
  проекте уже есть, её просто применяют не везде.
- Один только вынос тестов опускает под 600 строк **34** файла из 173. Остальные
  **105** требуют настоящего разбиения кода — это основной объём работы.
- `crates/victory-gpu/src/host.rs` — **938 KiB** при жёстком лимите `xtask policy`
  в **1 MiB**. Это уже не эстетика: следующая крупная правка в нём заблокирует
  коммит. `emit/lower.rs` — 660 KiB, `descriptor/host.rs` — 565 KiB.
- Предлагаю два этапа: **(1) вынос тестов** (механический, безопасный, даёт сразу
  ~100 тыс. строк из `src/`), **(2) разбиение кода** — с пяти гигантов, дальше по
  убыванию. Порог 600 — мягкий, 800 — жёсткий, табличные файлы — исключение.

---

## 2. Как считалось

Скрипт на C# (файловый, вне репозитория) обошёл все `.rs` вне `target/`, посчитал
строки и нашёл блоки `#[cfg(test)] mod …` с балансировкой скобок; отдельно `rg`
подтвердил число `#[test]` (3 003). Цифры по вложенным тест-модулям — верхняя
оценка (вложенный модуль считается дважды); для решений это не важно.

Полный список 173 файлов — в приложении A.

---

## 3. Что показала инвентаризация

### 3.1. По крейтам

`lines` — все строки `src/`, `test lines` — сумма найденных тестовых модулей,
`>600` — число файлов длиннее 600 строк.

| крейт / каталог | файлов | строк | тестовых строк | >600 |
|---|---:|---:|---:|---:|
| `crates/victory-gpu` | 175 | 215 981 | 50 881 | 73 |
| `crates/victory-shader` | 71 | 95 800 | 19 156 | 32 |
| `crates/victory-hle` | 60 | 57 711 | 16 122 | 26 |
| `crates/victory-formats` | 17 | 24 814 | 4 483 | 12 |
| `crates/victory-loader` | 23 | 11 542 | 3 405 | 5 |
| `apps/victory` | 18 | 10 765 | 2 265 | 5 |
| `crates/victory-net` | 9 | 5 174 | 1 272 | 2 |
| `crates/victory-game` | 7 | 3 661 | 1 318 | 3 |
| `crates/victory-pe` | 4 | 1 639 | 995 | 2 |
| `crates/victory-pipeline` | 2 | 848 | 490 | 1 |
| `crates/victory-core` | 6 | 1 161 | 357 | 0 |
| `crates/victory-mods` | 6 | 1 165 | 185 | 0 |
| `crates/victory-mods-hud` | 2 | 1 144 | — | 1 (это `src/tests.rs`) |
| `crates/victory-trace` | 6 | 1 647 | 66 | 0 |
| `crates/victory-mcp` | 6 | 1 178 | 19 | 0 |
| `tools/victory-mods-lua` | 12 | 8 113 | 237 | 4 (включая `src/tests.rs`) |
| `tools/victory-assets` | 10 | 4 366 | 910 | 3 |
| `tools/victory-coop-*` | 4 | 4 542 | 475 | 4 |
| `xtask` | 3 | 534 | 112 | 0 |

Вывод: 85 % проблемы — `victory-gpu`, `victory-shader`, `victory-hle`. Начинать надо
там, а не с `victory-core`.

### 3.2. Худшие файлы (топ-25)

`tests` — строки внутри тестовых модулей, `после` — размер production-кода, если
тесты просто вынести.

| файл | строк | tests | после |
|---|---:|---:|---:|
| `crates/victory-gpu/src/host.rs` | 20 933 | 2 948 | 17 985 |
| `crates/victory-shader/src/emit/lower.rs` | 15 166 | 0 | 15 166 |
| `crates/victory-gpu/src/descriptor/host.rs` | 13 170 | 4 126 | 9 044 |
| `crates/victory-gpu/src/shadow.rs` | 12 182 | 2 884 | 9 298 |
| `crates/victory-gpu/src/draw.rs` | 10 467 | 1 888 | 8 579 |
| `crates/victory-gpu/src/resource.rs` | 9 519 | 3 043 | 6 476 |
| `crates/victory-shader/src/emit/bitcode/opt.rs` | 8 429 | 6 034 | 2 395 |
| `crates/victory-gpu/src/watch.rs` | 7 695 | 2 794 | 4 901 |
| `crates/victory-shader/src/emit/rayquery.rs` | 7 591 | 0 | 7 591 |
| `crates/victory-hle/src/modules/xmem.rs` | 6 238 | 1 946 | 4 292 |
| `crates/victory-hle/src/modules/gameinput.rs` | 6 109 | 1 418 | 4 691 |
| `crates/victory-shader/src/resource.rs` | 5 612 | 2 668 | 2 944 |
| `crates/victory-shader/src/emit/mod.rs` | 5 564 | 3 248 | 2 316 |
| `crates/victory-gpu/src/list.rs` | 5 074 | 747 | 4 327 |
| `crates/victory-hle/src/modules/dstorage.rs` | 4 904 | 1 808 | 3 096 |
| `crates/victory-gpu/src/hwrt.rs` | 4 819 | 368 | 4 451 |
| `crates/victory-gpu/src/indirect.rs` | 4 715 | 3 980 | 735 |
| `crates/victory-gpu/src/texture.rs` | 4 424 | 1 096 | 3 328 |
| `crates/victory-gpu/src/streamline.rs` | 4 022 | 448 | 3 574 |
| `crates/victory-shader/src/emit/lds.rs` | 3 992 | 1 565 | 2 427 |
| `crates/victory-gpu/src/pipeline/host.rs` | 3 988 | 2 273 | 1 715 |
| `crates/victory-gpu/src/descriptor.rs` | 3 966 | 865 | 3 101 |
| `crates/victory-formats/src/bcpack.rs` | 3 854 | 1 987 | 1 867 |
| `crates/victory-gpu/src/replay/play.rs` | 3 699 | 46 | 3 653 |
| `crates/victory-hle/src/modules/xasync.rs` | 3 512 | 1 565 | 1 947 |

### 3.3. Тесты

- **3 003** атрибута `#[test]` (в `AGENTS.md` написано 1 233 — цифра устарела в 2,4 раза).
- **139** из 173 больших файлов содержат тесты внутри; это ≈400 блоков `mod …tests`.
- Тестовые модули бывают огромными: `opt.rs::tests` — 4 552 строки, `descriptor/host.rs::tests` — 3 555, `indirect.rs::tests` — 3 333, `resource.rs::tests` — 3 043, `emit/mod.rs::tests` — 2 550.
- Уже существуют правильные примеры, на которые надо опираться:
  - `crates/victory-shader/src/emit/valu_tests.rs` и ещё 21 файл `*_tests.rs`, подключённые как `#[cfg(all(test, windows))] mod valu_tests;`;
  - `crates/victory-shader/src/emit/lower/tests.rs` — тесты `lower.rs` уже вынесены;
  - `crates/victory-mods-hud/src/tests.rs`, `tools/victory-mods-lua/src/tests.rs`;
  - `crates/*/tests/` (gpu, hle, loader, mcp, trace) и `apps/victory/tests/` — интеграционные.

То есть проект уже использует все три нужных механизма. Задача — применить их
последовательно, а не изобретать новый.

---

## 4. Куда выносить тесты

Это ключевое техническое ограничение, поэтому явно.

`apps/victory/tests/*.rs` — это **интеграционные тесты**: отдельный крейт, который
видит только `pub` API и запускает бинарник через `env!("CARGO_BIN_EXE_victory")`.
Внутренние тесты так вынести нельзя: они лезут в приватные поля и функции
(`use super::*`), а часть — в тест-хелперы соседних модулей.

Примеры, которые это доказывают:

- `crates/victory-gpu/src/indirect.rs` объявляет `pub(crate) mod tests` с `WarpHarness`;
  его используют `ambient.rs`, `compose.rs`, `descriptor/host.rs`, `inplace.rs`, `port.rs`.
- `crates/victory-shader/src/resource.rs` — `pub(crate) mod tests` с константами
  `WATERFALL_*`, которые нужны тестам `emit/waterfall_tests.rs`, `emit/lower/tests.rs`,
  `emit/bitcode/opt.rs`.
- `lower.rs` держит `#[cfg(test)]`-хуки прямо в production-коде (строки 91–112, 664).

Поэтому — три механизма, и выбор между ними жёсткий.

### A. Основной: файл-сосед внутри `src/` (unit-тесты с доступом к приватному)

Было:

```rust
// src/host.rs
#[cfg(test)]
mod tests { … 2 948 строк … }
```

Стало:

```rust
// src/host.rs
#[cfg(test)]
mod tests;
```

```rust
// src/host/tests.rs
use super::*;
… тот же код байт в байт …
```

Свойства:

- Модуль остаётся **ребёнком того же модуля**, поэтому `super::*`, приватные поля,
  приватные функции и `pub(crate)`-хелперы работают без изменений.
- Диф — чистый перенос; семантика не меняется.
- `#[cfg(...)]` с объявления переносится как есть (`#[cfg(all(test, windows))]` и т. п.).
- Если модуль назывался `pub(crate) mod tests` — видимость сохраняется.
- Если тестовых модулей несколько (`tests`, `refresh_tests`, `batch`, `hw_tests`) —
  каждый становится отдельным файлом в каталоге модуля: `src/host/refresh_tests.rs`,
  `src/host/batch.rs` (имя модуля = имя файла).

Это ровно то, что уже сделано в `emit/` и `emit/lower/`. Так выносится **~95 %**
внутренних тестов.

### B. Для публичного контракта: `crates/<crate>/tests/*.rs`

Как `apps/victory/tests` и `crates/victory-trace/tests/session.rs`: отдельный
крейт, только `pub` API, `dev-dependencies`, `tests/common/mod.rs` для общих
хелперов, `#![cfg(windows)]` где нужно.

Сюда идут **не** «все тесты», а те, что проверяют поведение через публичный API:
`victory-formats` (`bcpack::decode`, `texture::Layout`), `victory-pe` (разбор
синтетического PE), `victory-pipeline` (`Cache`), `victory-game` (`sgd5`),
`victory-net` (`protocol`), `victory-shader` (`emit::translate`). Это же место для
новых end-to-end тестов.

Правило: **не расширять `pub` API крейта только ради переезда теста**. Если тесту
нужно приватное — он остаётся в A.

### C. Отклонённый вариант: `tests/unit/*.rs` + `#[path]`

Технически можно держать unit-тесты в `tests/unit/` и подключать их в `src` через
`#[path = "../../../tests/unit/host.rs"] mod tests;`. Cargo не компилирует
подкаталоги `tests/` как отдельные targets, так что это работало бы. Но:

- IDE и `rust-analyzer` хуже понимают такие модули;
- `tests/` перестаёт означать «интеграционные тесты»;
- выгоды над A нет.

Не рекомендую. Если всё же нужен именно каталог `tests/` у крейта — это B.

---

## 5. Правила разбиения production-кода

1. **Один файл — одна ответственность.** Имя файла должно отвечать на вопрос
   «что здесь», а `//!`-док объясняет «почему» (в проекте это уже норма).
2. **Целевые размеры:** 400–600 строк — норма; 800 — жёсткий предел; 1 200 —
   только для таблиц/диспетчеризации; сгенерированные таблицы (`bcpack_goldens/*`,
   `gfx10/opcodes.rs`) — исключение и в лимит не входят.
3. **Структура:** там, где уже есть `foo.rs` + `foo/` (`host`, `pipeline`, `streamline`) —
   продолжать так; где `foo/mod.rs` (`emit`, `replay`, `gfx10`, `hle/modules`) —
   продолжать так. Не смешивать два стиля в одном модуле.
4. **`impl` можно разносить по дочерним модулям.** Приватные поля структуры видны
   потомкам модуля, где она объявлена, поэтому `impl Host` в `host/residency.rs`
   имеет доступ к полям `Host` из `host.rs`. Но **метод, объявленный в дочернем
   модуле, приватный для этого модуля** — если его зовут из `host.rs` или соседа,
   ему нужен `pub(super)` (виден в `host` и ниже) или `pub(crate)`.
   Это основная механическая правка при разбиении: `fn` → `pub(super) fn`.
5. **Переносить байт в байт.** В проекте нет `cargo fmt`-гейта и дерево не
   отформатировано (`AGENTS.md` прямо запрещает `cargo fmt`), поэтому любой
   перенос — это cut/paste без переформатирования. Единственные правки —
   `mod`/`use`/видимость.
6. **Док переезжает с кодом.** Абзац `//!`/`///`, объясняющий подсистему, уезжает
   в новый файл вместе с ней, а не копируется.
7. **Один коммит — один файл или один крейт.** Сообщение перечисляет, что куда
   переехало; проверка `git diff --color-moved` должна быть осмысленной.
8. **Ссылки на строки в документации.** В `docs/` 178 ссылок вида `file.rs:1234`
   (170 из них — в `docs/unified-memory-audit.md`). После разбиения их надо
   обновить или заменить на имена символов. Это отдельная задача в каждом батче.

---

## 6. Карты разбиения P0 (пять гигантов)

Точные границы решаются при чтении файла, но целевая карта такая.

### 6.1. `crates/victory-gpu/src/host.rs` — 20 933 строки

Сейчас: 554 top-level объявления, шесть `impl Host`, один `impl HostList`,
`Batch`, `Presenter`, `Meter`, `RelayBack`, `Budget`, `Spare`, `Deferred`, 26
файлов уже вынесены в `host/`.

| новый файл | что переезжает | откуда |
|---|---|---|
| `host.rs` (фасад) | док, `Host` (структура), `Send`/`Sync`, `create`, ре-экспорты | 1–260, 1 647–1 869 |
| `host/device.rs` | `pc_state`, `texture_state`, `MappedBarrier`, `Aside`, `mapped`, `with_copy_queue_sync`, `not_resident`/`buffer_*` | 23–545 |
| `host/residency.rs` | `residency_priority*`, `resident*`, `hot`, `settle`, `wait_asked` | 455–806 |
| `host/retired.rs` | `Retired`, шарды, `bury`, `sweep`, `removal_context` | 89–130, 1 000–1 250 |
| `host/lists/` | `HostList` + `impl HostList` (2 173 строки) → `record.rs`, `parts.rs`, `repair.rs` | 2 269, 11 167–13 340 |
| `host/planes.rs` | `plane_views`, `PlanePass`, `record_plane_pass`, `record_twin_copy` | 2 708–3 100 |
| `host/spare.rs` | `Budget`, `Spare`, `take_chunk_kind`, `give_chunks_to`, `trim_spare_chunks` | 3 228–3 900 |
| `host/card.rs` | `CardWork`, `CardPlan`, `CARD_COMPARE*`, `card_batch_pass`, `CaptureRing` | 3 927–4 520 |
| `host/late.rs` | `Step`, `Deferred`, `Drop`, `late*`, `off_line`, `split_send` | 4 519–5 600 |
| `host/relay/` | `relay_worker`, `RelayBack`, `late_line`, `beside`, ожидание/заполнение линий → `fly.rs`, `fill.rs`, `blame.rs` | 5 600–7 500 |
| `host/batch.rs` | `Batch` + `impl Batch`, `sift_*`, `front_spans_into` | 13 707–14 777 |
| `host/mapped_io.rs` | `copy_mapped`, `read_sparse`, `read_there`, `read*`, `write_mapped` | 14 782–15 126 |
| `host/present/` | `swap_format`, `present_aside`, `Presenter`, `Meter`, `FrameTimes`, `impl Host` презентации → `swap.rs`, `meter.rs`, `seen.rs` | 15 126–18 535 |
| `host/defrag.rs` | `defrag_buffer`, счётчики, `indirects_around` | 18 569–18 808 |
| `host/tests…` | `bury_tests`, `tests`, `relay_tests`, `beside`, `late_tests`, `written_spans_tests`, `present_aside`, `present_seen`, `packed_present_tests`, `title_window_tests`, `spare`, `refresh_tests`, `batch` | по объявлениям |

Итог: ~15 production-файлов, самый большой — `host/lists/record.rs` ~800 строк.
`host.rs` — ~400 строк.

### 6.2. `crates/victory-shader/src/emit/lower.rs` — 15 166 строк

Сейчас: **один** `impl<'a> Lower<'a>` на 13 786 строк, **235 методов**. Разбиение
уже начато: `lower/analysis.rs`, `memory.rs`, `minmax.rs`, `pair.rs`, `trips.rs`,
`geometry.rs`, `cube_array.rs`, `round16.rs`, `amd.rs`, `tests.rs` — и их доки
прямо говорят «moved out of lower.rs to stay under the file-size limit». Продолжаем
ту же схему: `impl`-блок в дочернем файле, `mod x;` в `lower.rs`.

| новый файл | методы (по именам) |
|---|---|
| `lower/setup.rs` | `new`, `new_with`, `run`, `code_dword`, `flat`, `find_sections`, `section_inst`, `shape`, `active_f64_sum`, `add_halves`, `half_sum`, `exported_out`, `has_done_export`, `inputs`, `pops_collision`, `input`, `pixel_mask`, `compute_id` |
| `lower/io.rs` | `find_input`, `load_input`, `load_any_input`, `get`, `lazy_barycentric`, `barycentric`, `interp`, `interp_planned_channels`, `plan_interp_modes`, `eval_channel`, `per_vertex`, `interpolated`, `vertex_input` |
| `lower/userdata.rs` | `i32_of`, `kept_half`, `user*`, `read_as_number`, `computed_with`, `is_counter`, `entry`, `find_coherent`, `address_plus`, `memory*`, `look_before`, `root_address`, `root_memory`, `raw_dwords`, `smem`, `code_smem`, `constants_raw`, `cbuffer_dword`, `load_subword`, `format_load`, `norm_quotient`, `exact_norm`, `d16_channels`, `built_offset`, `root_bias` |
| `lower/descriptors.rs` | `used_kind`, `heap_handle_noted`, `loaded_mark_key`, `mark_key_dominates`, `mark_sampled`, `handle`, `raw_twin`, `descriptor_phi`, `register_sampler`, `sampler_phi_choice`, `collect_constant_samplers`, `sampler_index_phi`, `slot_stride`, `integer_view`, `slot_word`, `lane_heap_index`, `fetched_index`, `heap_index` |
| `lower/operands.rs` | `mask_dword`, `mask_number`, `operand`, `f16_operand`, `as_float`, `as_int`, `sdwa_src`, `select_bits`, `fsrc`, `src*`, `scrub_nan*`, `unary`, `binary`, `fmad`, `round_half`, `f16_*`, `bfe`, `clamp_hdr*`, `is_nan_f32`, `fract`, `trig_turns`, `mul_hi`, `legacy_mul` |
| `lower/valu.rs` | `valu*`, `dpp`, `valu_op`, `src64`, `f64_*`, `join64`, `split64`, `half_src`, `half_fsrc`, `write_half`, `valu16*`, `cvt_norm16`, `packed_src`, `fmac_half`, `packed16`, `integer`, `compare` |
| `lower/lds_ops.rs` | `atom`, `ds`, `lds_float_min_max`, `lds_float_pick`, `lds_meeting`, `memory_fence`, `uav_sync`, `exchange_*`, `meet`, `meeting_index`, `group_sync`, `wave_base`, `console_thread`, `console_lane`, `tally_lane`, `lds_tally`, `flush_meet_totals`, `zero_meet_slots`, `hoist_lds_inits` |
| `lower/control.rs` | `guard`, `effect_guard`, `set`, `write*`, `sdwa_dst`, `place_bits`, `begin_guarded`, `end_guarded`, `exit`, `end_exit`, `find_exit_caps`, `limit_test`, `enter_loop`, `count_iteration`, `count_on`, `loop_cap`, `find_trips`, `abort_block`, `edge`, `fill_phis` |
| `lower/waves.rs` | `cross_lane`, `thread_id`, `wave`, `lane_index`, `quad_*`, `helpers_read`, `first_lane*`, `helper_lane`, `src_lane_active`, `read_lane`, `packed_word`, `float_of`, `vgprs`, `first_thread_init`, `wave_wide`, `all_lanes`, `lane_bit*`, `pair_high`, `scc_some`, `reached_by_group`, `both_halves`, `order_waves`, `half_meet_at` |
| `lower/mesh.rs` | `mesh_prologue`, `mesh_thread`, `particle_*`, `image`, `cube_direction`, `buffer`, `export`, `emit_indices`, `unnamed_row` |
| `lower/predicates.rs` | `dead`, `uniform_test`, `is_mask`, `sop`, `quad_mask`, `add_sub_carry`, `scc_in`, `within_exec`, `wide_loads` |

Каждый файл ~1 200–1 500 строк; после этого `lower.rs` — ~1 300–1 400 (типы,
константы, фасад), остальное разложено. Методы, которые зовутся из `lower.rs`
или соседей, получают `pub(super)`.

### 6.3. `crates/victory-gpu/src/descriptor/host.rs` — 13 170 строк

Сейчас: `HostHeap` (структура + четыре `impl`, один из них 2 997 строк), `Slots`,
`Made`, `Spans`, `RemapQueue`, `DueBuckets`, `TextureQueue`, `QueueBatch`, `Due`,
`MipKeepStage`, `VisibleMipKeeps`, `MovedMips`, `Copied`, 6 тестовых модулей.

| новый файл | что переезжает |
|---|---|
| `descriptor/host/heap.rs` | `HostHeap`, его `impl`, `queue/queued/dynamic`, `make_*`, `free_dynamic`, `release*`, `keep*` |
| `descriptor/host/table.rs` | `Slots`, `Made`, `ListViews`, `cpu/put/has_view_place/view_place` |
| `descriptor/host/queue.rs` | `QueueMarks`, `DueBuckets`, `TextureQueue`, `QueueBatch`, `Due` (2 043–2 900) |
| `descriptor/host/spans.rs` | `Spans`, `RemapQueue`, `page_written`, `remapped` (935–1 400) |
| `descriptor/host/views.rs` | `view_elements`, `staged`, `buffer_range`, `buffer_copy`, `buffer_view_ok`, `buffer_format_support`, `buffer_srv`, `buffer_uav`, `fits` |
| `descriptor/host/twins.rs` | `twin_uav`, `constant_descs`, `constant_twinned`, `make_twinned`, `from_base`, `kin` |
| `descriptor/host/mips.rs` | `MipKeepStage`, `VisibleMipKeeps`, `MovedMips`, `compare_moved_mips`, `Copied` |
| `descriptor/host/limits.rs` | `max_shader_visible_views`, `probe_view_limit`, `slot_story`, `shown_bytes`, `zero_alloc` |
| `descriptor/host/tests…` | `tests` (3 555), `zero_alloc_tests`, `bake_flip_tests`, `audit_regressions`, `view_limit_tests`, `changed_records_tests` |

### 6.4. `crates/victory-gpu/src/shadow.rs` — 12 182 строки

| новый файл | что переезжает |
|---|---|
| `shadow.rs` (фасад) | `Shadow` (структура), `Drop`, ре-экспорты |
| `shadow/card.rs` | `CardCpu`, `Card`, `cards`, `default_card_limits_mb`, `card_limits`, `card_admission`, `card_room_for`, окна, `SentRuns`, `card_dirty`, `stale_pages` (100–1 600) |
| `shadow/relay.rs` | `Flights`, `SnapshotPool`, `give_back` (1 837–2 500) |
| `shadow/wide.rs` | `Workers`, `wide_each*`, `run_scoped_helper`, `workers`, `queued`, `copy_wide` (2 487–3 500) |
| `shadow/memclass.rs` | `mem_class`, `class_pieces`, `unified_*` (3 963–4 300) |
| `shadow/merged.rs` | `changed_runs`, `find_all`, `find_pieces`, `word_runs*`, `put_changed`, `back_piece` (3 734–5 232) |
| `shadow/lifecycle.rs` | `impl Shadow`: `take`/`land`/`let_go`/`same_bytes`/`let_go_idle`/`memory` |
| `shadow/lookup.rs` | `find_any`, `for_each_overlapping`, `find_root_cbv`, `lookup_buffer`, `by_address`, `loose`, `made_window` (9 282–10 215) |
| `shadow/exact.rs` | `ExactPool`, `ExactStore`, `exact` (10 382–11 000) |
| `shadow/buffers.rs` | `Buffers` (8 893–9 000) |
| `shadow/tests…` | `card_tests`, `relay_tests`, `snapshot_pool_tests`, `difference_tests`, `wide_tests`, `merge_tests`, `piece_tests`, `landing_tests`, `parts_tests`, `land_tests`, `graphics_heap_tests`, `write_combined_tests`, `gpu_readonly_tests`, `window_tests`, `exact_tests`, `wide_chunk_tests`, `root_cbv_tests`, `buffer_lookup_tests`, `file_backing_tests` |

### 6.5. `crates/victory-gpu/src/draw.rs` — 10 467 строк

| новый файл | что переезжает |
|---|---|
| `draw.rs` (фасад) | `State` (структура), `new` |
| `draw/record/` | два `impl State` (4 758 + 910) → `draws.rs`, `copies.rs`, `clears.rs`, `indirect.rs`, `predication.rs`, `views.rs` |
| `draw/heaps.rs` | `HeapRanges`, `heap_buffer_pass` (986–2 096) |
| `draw/signature.rs` | `host_signature` (7 829) |
| `draw/shared.rs` | `SharedTables` (8 133–8 295) |
| `draw/readback.rs` | `readable` (8 322) |
| `draw/tests…` | `heap_range_tests`, `first_upload_window_tests`, `tests`, `scissor_clamp_tests`, `zero_alloc_tests`, `root_cbv_tests` |

---

## 7. Карты P1 (короче)

| файл | куда |
|---|---|
| `gpu/src/resource.rs` (9,5K) | `resource/decide.rs` (room, first upload), `resource/letgo.rs` (`let_go_idle`, reclaim, слои), `resource/census.rs`, `resource/host_texture.rs`, `resource/twin.rs`, `resource/footprint.rs`, тесты |
| `gpu/src/watch.rs` (7,7K) | `watch/epochs.rs`, `watch/ask.rs`, `watch/guards.rs`, `watch/blocks.rs`, `watch/landing.rs`, тесты |
| `gpu/src/list.rs` (5K) | `list/barrier.rs`, `list/copy.rs`, `list/clear.rs`, `list/indirect.rs`, `list/state.rs`, `list/methods.rs`, тесты |
| `gpu/src/texture.rs` (4,4K) | `texture/upload.rs`, `texture/alias.rs`, `texture/zeros.rs`, `texture/staging.rs`, тесты |
| `gpu/src/indirect.rs` (4,7K) | только тесты (84 % файла) → 735 строк production |
| `gpu/src/pipeline/host.rs`, `make.rs`, `library.rs` | вынос тестов, затем `pipeline/host/` по фазам подготовки PSO |
| `hle/modules/xmem.rs` (6,2K) | `xmem/virtual.rs`, `xmem/physical.rs`, `xmem/pool.rs`, `xmem/soft.rs`, `xmem/abi.rs`, тесты |
| `hle/modules/gameinput.rs` (6,1K) | `gameinput/padtape.rs`, `gameinput/hid.rs`, `gameinput/hub.rs`, `gameinput/ui.rs`, `gameinput/host.rs`, `gameinput/xinput_route.rs`, тесты |
| `hle/modules/dstorage.rs` (4,9K) | `dstorage/scheduler.rs`, `dstorage/lanes.rs`, `dstorage/execute.rs`, `dstorage/stream_log.rs`, `dstorage/stuck.rs`, тесты |
| `formats/src/bcpack.rs` (3,9K) | тесты; `bcpack/{tables,lane,bc6,bc7}.rs`; `bcpack_goldens/*` — таблицы, не трогаем |
| `formats/src/texture.rs` (2,8K) | тесты; `texture/layout.rs`, `texture/xor.rs`, `texture/detile.rs` |
| `loader/src/heap_sites.rs` (2,9K) | `heap_sites/frames.rs`, `heap_sites/recipes.rs`, `heap_sites/apply.rs`, тесты |
| `net/src/session.rs` (2,2K) | `session/tick.rs`, `session/lobby.rs`, `session/transport.rs`, тесты |
| `apps/victory/src/play.rs` (2,4K) | тесты; `play/settings.rs`, `play/profile.rs`, `play/launch.rs` |
| `apps/victory/src/run.rs` (2,2K) | тесты; `run/prepare.rs`, `run/bind.rs`, `run/spawn.rs` |
| `tools/victory-assets` | вынос тестов; `capture.rs` → `capture/` по формату |

---

## 8. План по фазам

### Фаза 0 — подготовка (1 коммит)

1. Закоммитить или спрятать текущую работу: в дереве **18 изменённых файлов + 2
   новых**, в том числе `victory-gpu/src/host.rs`, `host/menu.rs`, `apps/victory/src/play.rs`,
   `main.rs`, `lifecycle.rs`. Рефакторинг на грязном дереве делать нельзя — конфликты
   будут именно в тех файлах, которые делим.
2. Зафиксировать baseline: `cargo test --workspace --locked` (или по крейтам) и
   список тестов `cargo test -p <crate> --lib -- --list` в файл.
3. Добавить `cargo xtask layout` — отчёт «файл → строки / тестовые строки / статус»
   и `--check` с allowlist для таблиц. Это же станет CI-гейтом в фазе 4.
4. Положить этот план в `docs/source-layout.md` (после согласования).

**Выход:** чистое дерево, зелёный baseline, инструмент измерения.

### Фаза 1 — вынос тестов (6 батчей, ~8–12 сессий)

Порядок — по концентрации:

1. `victory-shader` — 33 модуля, 19 156 строк тестов (часть уже вынесена; добить
   `emit/mod.rs::tests` 2 550, `emit/bitcode/opt.rs` 4 552 + `hw_tests` 1 482,
   `resource.rs` 2 668, `lds.rs` 1 565, `ir.rs`, `native.rs`, `structure.rs`).
2. `victory-gpu` — 223 модуля, 50 881 строка. Тремя подбатчами:
   `descriptor/` + `draw/` + `shadow/` + `resource/` + `watch/`; затем `host/`;
   затем остальное (`list`, `texture`, `pipeline`, `indirect`, `pool`, `queue`…).
3. `victory-hle` — 68 модулей, 16 122 строки (`xmem`, `gameinput`, `dstorage`,
   `xasync`, `kernel`, `files`, `lifecycle`…).
4. `formats` + `pe` + `pipeline` + `game` + `net` + `core` + `loader`.
5. `apps/victory` + `xtask`.
6. `tools/*` (`victory-assets`, `victory-coop-*`; в `mods-lua`/`mods-hud` уже вынесено).

Правила батча:

- Перенос байт в байт, только `mod`/видимость.
- `cargo test -p <crate> --lib -- --list` до и после — списки должны совпасть.
- `cargo clippy -p <crate> --all-targets -- -D warnings`.
- `cargo xtask policy` (лимит 1 MiB, длинные hex-строки).
- Один коммит на крейт/подбатч.

**Выход:** в `src/` не остаётся inline-блоков `mod tests { #[test] … }` — только
объявления `mod x_tests;`. Под 600 строк опускаются 34 файла. Исходники теряют
~100 тыс. строк тестового кода.

### Фаза 2 — P0-разбиение (5 файлов, ~10–15 коммитов)

`host.rs` → 15 файлов; `lower.rs` → 11; `descriptor/host.rs` → 9; `shadow.rs` → 10;
`draw.rs` → 8. По одному модулю за коммит, `cargo check -p` после каждого
перемещения, `cargo test -p` в конце файла.

**Выход:** пять самых больших файлов ≤800 строк; `host.rs` уходит от лимита 1 MiB.

### Фаза 3 — P1/P2 (остальные 105 файлов, ~20–30 коммитов)

Сначала 2 000–5 000 строк (`resource`, `watch`, `xmem`, `gameinput`, `list`,
`dstorage`, `bcpack`, `rayquery`, `hwrt`…), потом 1 000–2 000, потом 600–1 000.
Для мелких файлов часто достаточно одного-двух выносов.

### Фаза 4 — закрепление (1–2 коммита)

- `cargo xtask layout --check` в CI с allowlist (таблицы, сгенерированные файлы).
- `AGENTS.md`: обновить цифры (3 003 теста, 28 тестовых файлов), добавить правило
  «тесты — в `<module>/<name>.rs`, production — ≤800 строк».
- `ARCHITECTURE.md` и `docs/*` — обновить ссылки на файлы/строки, где разбиение
  их сломало.

### Оценка

| фаза | коммитов | сессий |
|---|---:|---:|
| 0 | 1 | 1 |
| 1 | 6–10 | 8–12 |
| 2 | 10–15 | 10–15 |
| 3 | 20–30 | 20–30 |
| 4 | 1–2 | 1–2 |

**Минимально достаточный вариант:** фазы 0–2. Он снимает 80 % боли, убирает риск
блокировки коммитов из-за 1 MiB и оставляет длинный хвост на потом.

---

## 9. Критерии приёмки

- `cargo test --workspace --locked` зелёный; списки тестов по крейтам совпадают
  с baseline (ни один тест не потерян).
- `cargo clippy --workspace --all-targets --locked -- -D warnings` и вариант с
  `--all-features` зелёные.
- `cargo xtask policy` зелёный.
- В `src/` нет inline-тел тестов: только `mod x_tests;`.
- Нет production-файлов >800 строк, кроме allowlist (таблицы, сгенерированный код).
- `git diff --color-moved` показывает переносы, а не переписывание.

---

## 10. Риски и как их снимать

| риск | снятие |
|---|---|
| Конфликты с текущей работой в `host.rs`, `menu.rs`, `play.rs` | фаза 0: сначала коммит/стэш |
| Потеря видимости при переносе `impl` в дочерний модуль | компилировать после каждого блока; `pub(super)` — механически |
| Тест-хелперы, используемые соседними модулями (`WarpHarness`, `WATERFALL_*`) | сохранять `pub(crate) mod tests;`, не делать их приватными |
| Случайное переформатирование (нет fmt-гейта) | только cut/paste; в ревью смотреть `--color-moved` |
| Новый файл упирается в policy (1 MiB / hex-строки) | `cargo xtask policy` после каждого батча; тесты с длинным hex — в существующих файлах |
| `cfg(windows)`/feature-гейты | атрибут переносится с объявления как есть |
| Ссылки `file.rs:1234` в docs гниют | отдельная задача в каждом батче; заменить на имена символов |
| CI замедляется от новых integration-targets | в фазе B — только несколько файлов на крейт, не сотни |

---

## 11. Что не трогаем

- `victory-src/kelvaroq/` — отдельная копия для сравнения.
- Вендорные SDK (`amd-sdk/`, `nvidia-sdk/`, `D3D12/`) и `target/`.
- Сгенерированные таблицы: `crates/victory-formats/src/bcpack_goldens/*`,
  `bcpack-tables.bin`, `heap_sites/frame_users.rs`.
- Уже вынесенные тестовые файлы (`*_tests.rs`, `src/tests.rs`) — их не переименовываем
  без причины.
- Поведение кода и сами тесты: только перемещение и видимость.

---

## Приложение A. Все файлы длиннее 600 строк

`tests` — строки внутри тестовых модулей (верхняя оценка для вложенных),
`после` — размер production-кода после выноса тестов.

| файл | строк | tests | после |
|---|---:|---:|---:|
| `crates/victory-gpu/src/host.rs` | 20933 | 2948 | 17985 |
| `crates/victory-shader/src/emit/lower.rs` | 15166 | 0 | 15166 |
| `crates/victory-gpu/src/descriptor/host.rs` | 13170 | 4126 | 9044 |
| `crates/victory-gpu/src/shadow.rs` | 12182 | 2884 | 9298 |
| `crates/victory-gpu/src/draw.rs` | 10467 | 1888 | 8579 |
| `crates/victory-gpu/src/resource.rs` | 9519 | 3043 | 6476 |
| `crates/victory-shader/src/emit/bitcode/opt.rs` | 8429 | 6034 | 2395 |
| `crates/victory-gpu/src/watch.rs` | 7695 | 2794 | 4901 |
| `crates/victory-shader/src/emit/rayquery.rs` | 7591 | 0 | 7591 |
| `crates/victory-hle/src/modules/xmem.rs` | 6238 | 1946 | 4292 |
| `crates/victory-hle/src/modules/gameinput.rs` | 6109 | 1418 | 4691 |
| `crates/victory-shader/src/resource.rs` | 5612 | 2668 | 2944 |
| `crates/victory-shader/src/emit/mod.rs` | 5564 | 3248 | 2316 |
| `crates/victory-gpu/src/list.rs` | 5074 | 747 | 4327 |
| `crates/victory-hle/src/modules/dstorage.rs` | 4904 | 1808 | 3096 |
| `crates/victory-gpu/src/hwrt.rs` | 4819 | 368 | 4451 |
| `crates/victory-gpu/src/indirect.rs` | 4715 | 3980 | 735 |
| `crates/victory-gpu/src/texture.rs` | 4424 | 1096 | 3328 |
| `crates/victory-shader/src/emit/wave64_tests.rs` | 4399 | 0 | 4399 |
| `crates/victory-formats/src/bcpack_goldens/bc6.rs` | 4361 | 0 | 4361 |
| `crates/victory-shader/src/emit/valu_tests.rs` | 4051 | 0 | 4051 |
| `crates/victory-gpu/src/streamline.rs` | 4022 | 448 | 3574 |
| `crates/victory-shader/src/emit/lds.rs` | 3992 | 1565 | 2427 |
| `crates/victory-gpu/src/pipeline/host.rs` | 3988 | 2273 | 1715 |
| `crates/victory-gpu/src/descriptor.rs` | 3966 | 865 | 3101 |
| `crates/victory-formats/src/bcpack.rs` | 3854 | 1987 | 1867 |
| `crates/victory-gpu/src/replay/play.rs` | 3699 | 46 | 3653 |
| `crates/victory-hle/src/modules/xasync.rs` | 3512 | 1565 | 1947 |
| `tools/victory-mods-lua/src/tests.rs` | 3454 | 0 | 3454 |
| `crates/victory-gpu/src/host/card_steps.rs` | 3428 | 1155 | 2273 |
| `crates/victory-formats/src/bcpack_goldens/bc7.rs` | 3296 | 0 | 3296 |
| `crates/victory-gpu/src/host/menu.rs` | 3142 | 753 | 2389 |
| `crates/victory-loader/src/heap_sites.rs` | 2883 | 1207 | 1676 |
| `crates/victory-gpu/src/replay/record.rs` | 2847 | 50 | 2797 |
| `crates/victory-gpu/src/pipeline/make.rs` | 2807 | 931 | 1876 |
| `crates/victory-formats/src/texture.rs` | 2760 | 1102 | 1658 |
| `crates/victory-shader/src/ir.rs` | 2576 | 631 | 1945 |
| `crates/victory-hle/src/mousehook.rs` | 2467 | 455 | 2012 |
| `crates/victory-gpu/src/inplace.rs` | 2438 | 574 | 1864 |
| `apps/victory/src/play.rs` | 2428 | 707 | 1721 |
| `crates/victory-gpu/src/pool.rs` | 2332 | 844 | 1488 |
| `crates/victory-gpu/src/queue.rs` | 2319 | 397 | 1922 |
| `crates/victory-formats/src/xma.rs` | 2236 | 866 | 1370 |
| `crates/victory-gpu/src/pipeline/library.rs` | 2233 | 523 | 1710 |
| `apps/victory/src/run.rs` | 2220 | 749 | 1471 |
| `crates/victory-net/src/session.rs` | 2220 | 396 | 1824 |
| `crates/victory-gpu/src/copystat.rs` | 2197 | 152 | 2045 |
| `crates/victory-hle/src/modules/kernel.rs` | 2128 | 552 | 1576 |
| `crates/victory-hle/src/modules/files.rs` | 2052 | 0 | 2052 |
| `crates/victory-hle/src/modules/lifecycle.rs` | 2029 | 647 | 1382 |
| `crates/victory-shader/src/structure.rs` | 2017 | 503 | 1514 |
| `crates/victory-gpu/src/capture/dlss.rs` | 1976 | 158 | 1818 |
| `crates/victory-gpu/tests/replay.rs` | 1943 | 0 | 1943 |
| `crates/victory-shader/src/emit/host.rs` | 1922 | 141 | 1781 |
| `crates/victory-gpu/src/ambient.rs` | 1919 | 723 | 1196 |
| `crates/victory-hle/src/modules/xg.rs` | 1909 | 518 | 1391 |
| `crates/victory-hle/src/modules/xgamesave.rs` | 1908 | 776 | 1132 |
| `crates/victory-shader/src/emit/lower/analysis.rs` | 1868 | 76 | 1792 |
| `crates/victory-gpu/src/pipeline.rs` | 1849 | 504 | 1345 |
| `crates/victory-gpu/src/host/send.rs` | 1840 | 730 | 1110 |
| `crates/victory-gpu/src/memory.rs` | 1813 | 90 | 1723 |
| `crates/victory-hle/src/modules/audio.rs` | 1811 | 591 | 1220 |
| `crates/victory-shader/src/native.rs` | 1802 | 810 | 992 |
| `crates/victory-shader/src/fold.rs` | 1711 | 0 | 1711 |
| `crates/victory-loader/src/crash.rs` | 1708 | 751 | 957 |
| `crates/victory-shader/src/emit/bitcode.rs` | 1706 | 368 | 1338 |
| `crates/victory-gpu/src/list/thin.rs` | 1683 | 301 | 1382 |
| `tools/victory-coop-player/src/lib.rs` | 1625 | 233 | 1392 |
| `crates/victory-gpu/src/tiles.rs` | 1598 | 856 | 742 |
| `crates/victory-formats/src/bcpack_goldens/bc5.rs` | 1579 | 0 | 1579 |
| `crates/victory-shader/src/emit/crosslane_tests.rs` | 1557 | 0 | 1557 |
| `crates/victory-shader/src/emit/wave.rs` | 1555 | 656 | 899 |
| `crates/victory-shader/src/emit/shader.rs` | 1458 | 34 | 1424 |
| `crates/victory-gpu/src/queue/behind.rs` | 1406 | 348 | 1058 |
| `crates/victory-shader/src/emit/diff_tests.rs` | 1400 | 0 | 1400 |
| `crates/victory-hle/src/modules/gameinput/playstation.rs` | 1392 | 355 | 1037 |
| `crates/victory-gpu/src/replay/play/diverge.rs` | 1385 | 0 | 1385 |
| `crates/victory-gpu/src/replay/snap.rs` | 1376 | 93 | 1283 |
| `crates/victory-hle/src/modules/net.rs` | 1370 | 450 | 920 |
| `crates/victory-shader/src/emit/lower/tests.rs` | 1364 | 0 | 1364 |
| `crates/victory-gpu/src/device.rs` | 1362 | 378 | 984 |
| `crates/victory-formats/src/bcpack_goldens/bc3.rs` | 1352 | 0 | 1352 |
| `crates/victory-gpu/src/streamline/fsr.rs` | 1348 | 165 | 1183 |
| `crates/victory-gpu/src/host/upcheck.rs` | 1343 | 671 | 672 |
| `crates/victory-shader/src/gfx10/opcodes.rs` | 1334 | 17 | 1317 |
| `tools/victory-assets/src/capture.rs` | 1294 | 467 | 827 |
| `apps/victory/src/translate.rs` | 1286 | 74 | 1212 |
| `crates/victory-gpu/src/heap_hooks.rs` | 1271 | 157 | 1114 |
| `crates/victory-gpu/src/alias_rt.rs` | 1251 | 420 | 831 |
| `tools/victory-mods-lua/src/api.rs` | 1207 | 0 | 1207 |
| `crates/victory-gpu/src/pipeline/known.rs` | 1203 | 433 | 770 |
| `crates/victory-gpu/src/capture.rs` | 1201 | 176 | 1025 |
| `crates/victory-gpu/src/shader_cache.rs` | 1179 | 437 | 742 |
| `crates/victory-gpu/src/texback.rs` | 1178 | 486 | 692 |
| `crates/victory-shader/src/emit/folded_tests.rs` | 1172 | 0 | 1172 |
| `crates/victory-hle/src/modules/gameinput/generic.rs` | 1165 | 219 | 946 |
| `apps/victory/src/main.rs` | 1159 | 202 | 957 |
| `crates/victory-shader/src/emit/intersect_tests.rs` | 1155 | 0 | 1155 |
| `crates/victory-hle/src/modules/apu.rs` | 1128 | 439 | 689 |
| `crates/victory-loader/src/heap_sites/frame_users.rs` | 1112 | 0 | 1112 |
| `crates/victory-gpu/src/descriptor/slots.rs` | 1104 | 552 | 552 |
| `tools/victory-coop-avatar/src/lib.rs` | 1101 | 43 | 1058 |
| `crates/victory-game/src/prompts.rs` | 1091 | 606 | 485 |
| `crates/victory-gpu/src/safecopy.rs` | 1082 | 491 | 591 |
| `crates/victory-loader/src/console_insn.rs` | 1082 | 311 | 771 |
| `crates/victory-gpu/src/timeline/report.rs` | 1075 | 249 | 826 |
| `crates/victory-hle/src/modules/media.rs` | 1072 | 355 | 717 |
| `crates/victory-hle/src/modules/xgameui.rs` | 1043 | 329 | 714 |
| `crates/victory-formats/src/bcpack_goldens/bc2.rs` | 1032 | 0 | 1032 |
| `tools/victory-mods-lua/src/engine.rs` | 1020 | 0 | 1020 |
| `crates/victory-formats/src/bcpack_goldens/bc4.rs` | 1004 | 0 | 1004 |
| `crates/victory-gpu/src/replay/wire.rs` | 1002 | 389 | 613 |
| `crates/victory-net/src/protocol.rs` | 999 | 229 | 770 |
| `crates/victory-gpu/src/host/panel.rs` | 992 | 144 | 848 |
| `crates/victory-gpu/src/host/place.rs` | 991 | 161 | 830 |
| `tools/victory-coop-vehicle/src/lib.rs` | 972 | 21 | 951 |
| `crates/victory-gpu/src/tilepool.rs` | 960 | 20 | 940 |
| `crates/victory-hle/src/modules/xcurl.rs` | 958 | 115 | 843 |
| `crates/victory-gpu/src/residency.rs` | 948 | 0 | 948 |
| `crates/victory-formats/src/gfx.rs` | 942 | 418 | 524 |
| `crates/victory-hle/src/modules/xstore.rs` | 940 | 372 | 568 |
| `crates/victory-shader/src/gfx10/sp3.rs` | 931 | 230 | 701 |
| `crates/victory-shader/src/io.rs` | 923 | 267 | 656 |
| `crates/victory-shader/src/emit/own_bits.rs` | 915 | 128 | 787 |
| `crates/victory-gpu/src/host/membench.rs` | 900 | 0 | 900 |
| `crates/victory-gpu/src/replay/edit.rs` | 896 | 318 | 578 |
| `crates/victory-gpu/src/replay/play/pixel.rs` | 886 | 92 | 794 |
| `crates/victory-shader/src/gfx10/fields.rs` | 880 | 0 | 880 |
| `tools/victory-mods-lua/src/overlay.rs` | 873 | 0 | 873 |
| `crates/victory-gpu/src/save_share.rs` | 855 | 287 | 568 |
| `tools/victory-coop-marker/src/lib.rs` | 844 | 178 | 666 |
| `crates/victory-formats/src/bcpack_goldens/bc1.rs` | 843 | 0 | 843 |
| `crates/victory-gpu/src/cores.rs` | 835 | 143 | 692 |
| `crates/victory-gpu/src/land.rs` | 828 | 0 | 828 |
| `crates/victory-shader/src/emit/intersect.rs` | 822 | 0 | 822 |
| `crates/victory-gpu/src/compose.rs` | 819 | 474 | 345 |
| `crates/victory-pipeline/src/cache.rs` | 814 | 490 | 324 |
| `apps/victory/src/warm.rs` | 811 | 137 | 674 |
| `crates/victory-gpu/src/book.rs` | 761 | 80 | 681 |
| `tools/victory-assets/src/main.rs` | 749 | 119 | 630 |
| `crates/victory-gpu/src/timeline/record.rs` | 737 | 12 | 725 |
| `crates/victory-hle/src/modules/dsp.rs` | 736 | 412 | 324 |
| `crates/victory-gpu/src/gpudetile.rs` | 728 | 340 | 388 |
| `crates/victory-shader/src/bvh.rs` | 716 | 424 | 292 |
| `crates/victory-gpu/src/dxr.rs` | 715 | 204 | 511 |
| `crates/victory-formats/src/swf.rs` | 713 | 110 | 603 |
| `crates/victory-gpu/examples/lut3d_probe.rs` | 712 | 0 | 712 |
| `crates/victory-gpu/src/texture/ahead.rs` | 706 | 158 | 548 |
| `crates/victory-game/src/prompt_glyphs.rs` | 700 | 161 | 539 |
| `crates/victory-gpu/src/object.rs` | 699 | 212 | 487 |
| `crates/victory-gpu/src/titlewrite/decode.rs` | 698 | 185 | 513 |
| `crates/victory-gpu/src/streamline/abi.rs` | 696 | 64 | 632 |
| `crates/victory-pe/src/image.rs` | 696 | 256 | 440 |
| `crates/victory-hle/src/modules/xpackage.rs` | 694 | 181 | 513 |
| `tools/victory-assets/src/shaders.rs` | 690 | 67 | 623 |
| `crates/victory-gpu/src/streamline/fg_rect.rs` | 689 | 122 | 567 |
| `crates/victory-shader/src/emit/ds_permute_tests.rs` | 677 | 0 | 677 |
| `crates/victory-hle/src/modules/mnk.rs` | 667 | 127 | 540 |
| `crates/victory-gpu/src/root.rs` | 665 | 395 | 270 |
| `crates/victory-hle/src/modules/xaudio2.rs` | 661 | 148 | 513 |
| `crates/victory-gpu/src/host/uav_pool.rs` | 659 | 397 | 262 |
| `crates/victory-shader/src/emit/waterfall_tests.rs` | 657 | 0 | 657 |
| `crates/victory-gpu/src/streamline/plan.rs` | 654 | 230 | 424 |
| `crates/victory-hle/src/modules/xuser.rs` | 653 | 230 | 423 |
| `crates/victory-game/src/prompts/hook.rs` | 650 | 205 | 445 |
| `crates/victory-mods-hud/src/tests.rs` | 646 | 0 | 646 |
| `crates/victory-pe/src/implib.rs` | 635 | 567 | 68 |
| `crates/victory-gpu/src/host/two_queues.rs` | 632 | 153 | 479 |
| `crates/victory-shader/src/emit/container.rs` | 624 | 203 | 421 |
| `crates/victory-gpu/src/compilemem.rs` | 623 | 244 | 379 |
| `crates/victory-hle/src/modules/xgameruntime.rs` | 620 | 186 | 434 |
| `crates/victory-loader/src/windows.rs` | 617 | 43 | 574 |
| `crates/victory-hle/src/modules/fidelityfx.rs` | 603 | 144 | 459 |

## Состояние на 2026-12-07 (вечер)

Тесты вынесены полностью (схема A) и интеграционные тесты B добавлены; P0 и P1 разбиты.
`cargo xtask layout` сейчас: **1 407 файлов, 192 ≥600 строк, 40 >800**.
`cargo test --workspace`, оба `clippy`-гейта и `cargo xtask policy` зелёные
(флейки `valu_tests` и `two_clients_meet_through_one_host` пропускаются).

Крупнейшие оставшиеся файлы:

| файл | строк |
|---|---:|
| `crates/victory-shader/src/emit/lower/mesh/image.rs` | 1 563 |
| `crates/victory-gpu/src/draw/textures.rs` | 1 547 |
| `crates/victory-shader/src/emit/lower/valu/core.rs` | 1 298 |
| `crates/victory-shader/src/emit/lower/rayquery/hit.rs` | 1 278 |
| `tools/victory-mods-lua/src/api.rs` | 1 206 |
| `crates/victory-gpu/src/streamline/fsr.rs` | 1 184 |
| `crates/victory-hle/src/modules/gameinput/host.rs` | 1 096 |
| `crates/victory-shader/src/emit/lower/userdata/memory.rs` | 1 084 |
| `crates/victory-gpu/src/shadow/dirty.rs` | 1 067 |
| `crates/victory-gpu/src/host/refresh.rs` | 1 067 |

Дальше — два разных случая:

1. **Много методов/функций.** Режется уже описанной процедурой: `move-items`
   по именам, `move-methods2` по методам, затем сдвиг `super::` на уровень и
   расширение видимости. Так разобраны десятки файлов; см. коммиты ветки.
2. **Одна функция больше 800 строк** (`mesh/image.rs::image` 954,
   `draw/textures.rs::heap_textures` 860, `valu/core.rs::valu_op` 1 084,
   `rayquery/hit.rs::find_triangle_hit_info` 805). Здесь переносить нечего:
   нужно выделять helper-методы внутри функции (параметры — используемые
   поля/локальные значения), сохраняя байт-в-байт поведение и проверяя
   тестами после каждого шага.

Ловушка: не применять массовое расширение видимости (`sed` по
`^(struct|const|static|fn) `) к файлам с сырыми строками шейдеров — оно
правит HLSL внутри `r#"…"#`. Так был испорчен `LUMA` в `ambient/shaders.rs`;
строки внутри шейдеров трогать нельзя.

`cargo xtask layout --check` в CI пока не включён: гейт красный (40 файлов),
включать его нужно после того, как список выше опустеет.
