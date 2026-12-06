# Zepi

[English](README.md) | [Русский](README.ru.md)

**Windows-воркспейс для кода и офисных документов с агентом внутри.**

Zepi соединяет редактор [Zed](https://github.com/zed-industries/zed) и агента
[pi](https://github.com/earendil-works/pi) через протокол ACP. В одном окне: код, терминал, git,
чат с моделью и просмотр/правка `.pptx`, `.docx`, `.xlsx` без установленного Microsoft Office.

> Статус: **бета**. Каждый [релиз](../../releases) указывает базовый Zed и версию pi
> в поставке.

## Возможности

| Область         | Что умеет                                                                                                                                    |
|:--------------- |:-------------------------------------------------------------------------------------------------------------------------------------------- |
| **Код**         | Полноценный редактор Zed: LSP, git, терминал, панели, темы, мультикурсор, командная палитра                                                  |
| **Агент**       | Чат с моделями провайдера, инструменты (файлы, поиск, PowerShell, codemode), субагенты, сессии (`/fork`, `/export`, `/compact`), MCP, скиллы |
| **Презентации** | `.pptx`: лента слайдов с зумом и поиском, правка текста, отправка слайда или области агенту                                                  |
| **Документы**   | `.docx`: постраничный просмотр, поиск, правка, отправка фрагмента агенту                                                                     |
| **Таблицы**     | `.xlsx`: листы, формулы, правка ячеек с сохранением на диск                                                                                  |
| **Рендер**      | `zepi office render` превращает pptx/docx/xlsx в PNG тем же движком, что рисует вьюер — без LibreOffice и Office                                  |

Агент работает с документами сам: в комплекте скиллы `zepi-office-docs`, `zepi-docx`, `zepi-xlsx`,
`zepi-deck-build`, `zepi-deck-design`, `zepi-office-qa` и встроенный Python 3.13 с python-docx,
openpyxl, python-pptx, pypdf и Pillow. Ставить ничего не нужно.

## Установка

1. Скачать последний установщик (`zepi-<version>-setup.exe`) со страницы [Releases](../../releases).
2. Запустить, подтвердить UAC. Программа ставится в `C:\Program Files\Zepi` и появляется в
   «Параметры → Приложения».
3. Выбрать компоненты:
   - **Zepi** — редактор и агент (обязательно);
   - **Python для документов Office** — нужен для `.docx`/`.xlsx`/`.pptx` (56 МБ).
4. Указать провайдера моделей: в настройках агента (`Settings → Agent`) или в
   `%LOCALAPPDATA%\Zepi\pi\models.json`. Готовых провайдеров в поставке нет — адрес и ключ каждый
   задаёт свои.

Настройки, сессии и скиллы живут в `%LOCALAPPDATA%\Zepi` и не затрагиваются обновлением. Zepi
проверяет [релизы](../../releases) и обновляется сам — через отдельный установщик с подтверждением.

### Требования

- Windows 10/11 x64.
- Провайдер моделей (любой OpenAI-совместимый endpoint или один из встроенных в pi).
- Для браузерных инструментов агента: Chromium-браузер с расширением **browse** (opencode, MIT).
  browse водит ваш реальный браузер (логины/SSO) через Rust-relay; ставится по требованию из
  Settings > Browser.
- Редактору и агенту системный рантайм не нужен (агент — bun-бинарь в поставке). Опциональные
  функции используют системные инструменты: Node.js для language servers/превью, bun для MCP. Python в поставке.

## Как это устроено

```
zepi.exe                 редактор + хост агента (Rust: Zed плюс оверлей Zepi)
agent.exe                bun-бинарь: ACP-адаптер + pi, без Node в рантайме
packages/                исходники адаптера/runtime + превью-хелперы
deps/python/             CPython 3.13 с документными библиотеками
native/                  внешний вид, дефолты pi, скиллы
```

Состояние — в `%LOCALAPPDATA%\Zepi\{zed,pi}`, картинки вьюеров и рендеры — в
`%LOCALAPPDATA%\Zepi\{temp,render}` (удаляются через 7 дней).

## Сборка из исходников

Установите [зависимости для сборки на Windows](docs/BUILD.md#prerequisites) и выполните из корня репозитория:

```powershell
npm ci
npm ci --prefix packages/acp --ignore-scripts
npm ci --prefix packages/runtime
python scripts\native.py fetch
```

Перед сборкой подготовьте библиотеки WebRTC для Windows и заголовок `stdalign.h` по инструкции
в [`docs/BUILD.md`](docs/BUILD.md#first-build). Затем соберите и запустите Zepi:

```powershell
python scripts\native.py prepare
.\win-build.cmd
.\scripts\build-agent.cmd
python scripts\win-run.py
```

## Настройки

Zepi читает собственные параметры из секции `zepi` файла Zed `settings.json`
(`%LOCALAPPDATA%\Zepi\zed\config\settings.json`), сгруппированные по областям:

```json
{
  "zepi": {
    "agent": {
      "threadLineHeight": 1.5,
      "composer": { "minLines": 5, "maxLines": 12 }
    },
    "office": {
      "reloadDebounceMs": 600,
      "raster": { "cacheCap": 12, "maxPixels": 6000000 },
      "pageGap": 14,
      "zoomStep": 10,
      "sheet": { "fontScale": 1.25 }
    }
  }
}
```

- `agent.threadLineHeight` — межстрочный интервал markdown в треде агента.
- `agent.composer.minLines` / `maxLines` — начальная / максимальная авто-высота композера.
- `office.reloadDebounceMs` — задержка перед перечитыванием изменённого office-файла.
- `office.raster.cacheCap` / `maxPixels` — размер кэша растра / бюджет пикселей на страницу (Word/PPTX).
- `office.pageGap` — зазор между страницами/слайдами в ленте.
- `office.zoomStep` — шаг zoom колесом, проценты.
- `office.sheet.fontScale` — калибровка шрифта таблиц относительно Excel (pt в px); подстройте,
  если текст выглядит крупнее или мельче, чем в Excel.

Значения перечитываются при изменении файла; перезапуск не нужен.

## Ограничения беты

- Установщик не подписан — SmartScreen предупредит о «неизвестном издателе».
- Модели не поставляются: без ключа агент не отвечает.

## Благодарности

- [Zed Industries](https://github.com/zed-industries/zed) — редактор и платформа gpui.
- [tony3liu](https://github.com/tony3liu/eido) — eido: первая связка Zed + pi на Windows,
  от которой Zepi ведёт происхождение.
- [Mario Zechner](https://github.com/earendil-works/pi) — агент pi и протокол ACP.
- [storytold](https://github.com/storytold) — gridcraft, deckcraft, wordcraft (движки документов).
- [browse](https://github.com/anomalyco/browse) (opencode, MIT) — автоматизация реального браузера: Rust-relay + Chromium-расширение.
- [browser-use](https://github.com/browser-use) — хелперы текстовой модели страницы (MIT).
- Сообщества Node.js и зависимостей из `Cargo.toml`/`package.json`.

## Лицензии

Код репозитория — **GPL-3.0-or-later** (`LICENSE`): оверлей производен от Zed (Apache-2.0 или
GPL-3.0-or-later, выбран GPL) и от eido. Пакеты pi — GPL-3.0-or-later. Вендорные
gridcraft/deckcraft/wordcraft остаются на MIT OR Apache-2.0, тексты и атрибуция — в их каталогах,
сводка — в `NOTICE`. Товарные знаки принадлежат владельцам.
