# Архитектура VIctory

VIctory запускает исходный x86-64 код игры в процессе Windows. Загрузчик готовит исполняемый образ, слой совместимости отвечает на вызовы консольных API, а графическая часть превращает команды D3D12.X и шейдеры RDNA2 в работу для D3D12 на ПК.

## Где искать по задаче

| Если работаешь с… | Назначение крейта | Модули и точки входа |
| --- | --- | --- |
| Путями к игре, кэшу и сохранениям, журналом или общей раскладкой клавиш | [victory-core](crates/victory-core/README.md) | [Конфигурация и пути](crates/victory-core/ARCHITECTURE.md) |
| Секциями EXE, списком импортов или символами из библиотеки COFF | [victory-pe](crates/victory-pe/README.md) | [Чтение образа и библиотеки](crates/victory-pe/ARCHITECTURE.md) |
| Загрузкой EXE и DLL игры, привязкой импортов, TLS или запуском потока | [victory-loader](crates/victory-loader/README.md) | [Путь от файла до точки входа](crates/victory-loader/ARCHITECTURE.md) |
| Консольной функцией, геймпадом, мышью, звуком, файлами или сохранениями | [victory-hle](crates/victory-hle/README.md) | [Реестр API и реализации](crates/victory-hle/ARCHITECTURE.md) |
| Командой рисования, памятью GPU, конвейером D3D12, меню F1 или выводом кадра | [victory-gpu](crates/victory-gpu/README.md) | [От устройства до экрана](crates/victory-gpu/ARCHITECTURE.md) |
| Просадкой в конкретном кадре, пиками памяти, частотой шейдеров или отчётом по сеансу | [victory-trace](crates/victory-trace/README.md) | [Счётчики, очередь и формат событий](crates/victory-trace/ARCHITECTURE.md) |
| Состоянием живого сеанса, телепортом или снимком кадра через MCP | [victory-mcp](docs/victory-mcp.md) | [Игровой мост](crates/victory-mcp/src/bridge.rs) · [Адаптер Palmhook](crates/victory-mods/src/mcp.rs) |
| Инструкцией GFX10, маской EXEC, привязкой ресурсов шейдера или выдачей DXIL | [victory-shader](crates/victory-shader/README.md) | [Стадии перевода](crates/victory-shader/ARCHITECTURE.md) |
| Раскладкой текстуры в памяти, блоками BCPack, звуком XMA2 или фигурами Scaleform | [victory-formats](crates/victory-formats/README.md) | [Форматы и их потребители](crates/victory-formats/ARCHITECTURE.md) |
| Ключом дискового кэша, повторным преобразованием или одновременной записью результата | [victory-pipeline](crates/victory-pipeline/README.md) | [От входных байтов до файла в кэше](crates/victory-pipeline/ARCHITECTURE.md) |
| Конкретной сборкой игры, записями SGD5 или значками кнопок в интерфейсе | [victory-game](crates/victory-game/README.md) | [Опознание сборки, форматы и подсказки](crates/victory-game/ARCHITECTURE.md) |

Чтобы найти прямых потребителей библиотеки, можно запросить обратное дерево Cargo. Например, `cargo tree --locked --workspace --invert victory-formats --edges normal --depth 1` показывает, какие пакеты используют раскладки и декодеры.

## От запуска до кадра

1. **Запуск.** Команда `victory run` читает конфигурацию, опознаёт сборку и передаёт образ загрузчику. Тот готовит рабочую копию, отображает её и DLL игры в процесс и связывает импорты. С ключом `--execute` управление доходит до потока игры. [Сборка запуска в CLI](apps/victory/src/run.rs)
2. **Вызов консольного API.** Для импортированной функции VIctory ищет свою реализацию в HLE, затем разрешённую функцию Windows, затем экспорт DLL игры. Для оставшихся импортов загрузчик ставит заглушку. Так один вызов заканчивается в обработчике сохранений, а создание графического устройства передаётся из HLE в GPU. [Порядок разрешения импортов](docs/architecture.md) · [Вход D3D12.X](crates/victory-hle/src/modules/d3d12x.rs)
3. **Подготовка графики.** Игра передаёт байты шейдеров при создании консольного конвейера. Когда требуется конвейер для ПК, графический слой берёт перевод из кэша или вызывает переводчик GFX10 → DXIL. Затем драйвер создаёт объект состояния конвейера (PSO) или восстанавливает его из своей библиотеки. Команда `victory shaders` прогревает переводы, а `victory warm` готовит известные конвейеры. [Кэш переводов](crates/victory-gpu/src/shader_cache.rs) · [Библиотека PSO](crates/victory-gpu/src/pipeline/library.rs)
4. **Вывод.** Графический слой связывает ресурсы с командами списка, отправляет работу в очередь D3D12 и передаёт готовые плоскости изображения на экран. Здесь сходятся масштабирование, композиция интерфейса и показ кадра. [Рисование](crates/victory-gpu/src/draw.rs) · [Вывод на экран](crates/victory-gpu/src/host.rs)

## Что лежит рядом с крейтами

| Где | Для чего открывать |
| --- | --- |
| [apps/victory](apps/victory/src/main.rs) | Команды пользователя и их аргументы. Обвязка запуска находится в [play.rs](apps/victory/src/play.rs), запуск самого образа — в [run.rs](apps/victory/src/run.rs). |
| [Cargo.toml](Cargo.toml), [rust-toolchain.toml](rust-toolchain.toml) | Состав рабочего пространства, общие зависимости, профили сборки и закреплённый инструментарий Rust. |
| [scripts](scripts/), [Play-Optimized.cmd](Play-Optimized.cmd), [victory.example.toml](victory.example.toml) | Сценарии запуска и замеров, профиль личной сборки и образец конфигурации путей. |
| [tools](tools/), [native-dstorage-bridge](tools/native-dstorage-bridge/README.md) | Вспомогательные инструменты, в том числе мост к Windows DirectStorage для чтения сжатых данных. |
| [tests/fixtures/hle-probe](tests/fixtures/hle-probe/), [тест загрузчика](crates/victory-loader/tests/load_probe.rs) | Собственный тестовый образ. Интеграционный тест собирает его отдельно и проходит путь загрузки без файлов игры. |
| [xtask](xtask/src/main.rs), [.githooks](.githooks/), [CI](.github/workflows/ci.yml) | Проверки репозитория. `cargo xtask policy` проверяет состав дерева, а сценарий CI задаёт команды проверки Rust. |
| [docs](docs/) | Подробности работы движка и тематические разборы. Для движения данных между CPU и GPU см. [память](docs/memory-separation.md), для воспроизведения записанного кадра — [replay](docs/replay.md). |

Пути к файлам игры, сохранениям и производным данным задаёт конфигурация. Кэш переводов и результаты захватов хранятся вне дерева исходников. [Правила хранения данных](docs/asset-policy.md)
