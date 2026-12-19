use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use zbus::blocking::{Connection, Proxy};

use myswitcher_core::Layout;

use crate::layout::LayoutController;
use crate::{parse_layouts_between, run_layout_command_shared};

const DEFAULT_KDE_SERVICE: &str = "org.kde.keyboard";
const KDE_PATH: &str = "/Layouts";
const KDE_INTERFACE: &str = "org.kde.KeyboardLayouts";

/// Q1/D17: срок жизни кэша списка раскладок. Инвалидации по OutOfBounds и
/// ошибке switch_to ловят только изменение ЧИСЛА раскладок; перестановка
/// тех же групп или переименование оставляют индексы в диапазоне, и
/// switch_to молча бил бы по чужому индексу.
const LAYOUT_CACHE_TTL: Duration = Duration::from_millis(1000);

/// Q1/D17: свежесть записи кэша: пустой кэш несвеж, заполненный — свеж
/// строго меньше `LAYOUT_CACHE_TTL` с момента заполнения.
fn cache_fresh(filled_at: Option<Instant>, now: Instant) -> bool {
    match filled_at {
        Some(filled_at) => now.saturating_duration_since(filled_at) < LAYOUT_CACHE_TTL,
        None => false,
    }
}

pub struct KdeLayoutController {
    connection: Option<Connection>,
    service: String,
    /// Раскладки KDE в исходном (сыром) порядке `getLayoutsList`: позиция =
    /// сырой индекс для `getLayout`/`setLayout`. `None` — неподдерживаемая
    /// раскладка (de и т.п.): она занимает позицию, но переключаться на неё
    /// движок не умеет. Компактный список сдвигает индексы и переключает
    /// не ту раскладку. Хранится с меткой заполнения: запись старше
    /// `LAYOUT_CACHE_TTL` считается протухшей и перечитывается.
    /// Долгосрочное решение — подписка на DBus-сигнал `layoutListChanged`
    /// интерфейса `org.kde.KeyboardLayouts` (сейчас TTL-заглушка).
    layouts_cache: Mutex<Option<(Instant, Vec<Option<Layout>>)>>,
}

impl Default for KdeLayoutController {
    fn default() -> Self {
        Self::new(DEFAULT_KDE_SERVICE)
    }
}

impl KdeLayoutController {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            connection: Connection::session().ok(),
            service: service.into(),
            layouts_cache: Mutex::new(None),
        }
    }
}

impl LayoutController for KdeLayoutController {
    fn backend_name(&self) -> &'static str {
        "kde-dbus"
    }

    fn current_layout(&self) -> Result<Layout> {
        let index = self.query_layout_index()?;
        match layout_at_raw_index(&self.query_layouts()?, index) {
            RawIndexLookup::Supported(layout) => Ok(layout),
            RawIndexLookup::Unsupported => {
                bail!("kde active layout at raw index {index} is not supported by myswitcher")
            }
            RawIndexLookup::OutOfBounds => {
                // Индекс вышел за пределы кэшированного списка: набор
                // раскладок в KDE изменился, кэш устарел — сбрасываем и
                // пробуем один раз со свежим списком.
                *self.layouts_cache.lock() = None;
                let layouts = self.query_layouts()?;
                match layout_at_raw_index(&layouts, index) {
                    RawIndexLookup::Supported(layout) => Ok(layout),
                    RawIndexLookup::Unsupported => bail!(
                        "kde active layout at raw index {index} is not supported by myswitcher"
                    ),
                    RawIndexLookup::OutOfBounds => {
                        bail!("kde layout index {index} is out of bounds")
                    }
                }
            }
        }
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        if let Err(error) = self.try_switch_to(layout) {
            // Неудачная смена (раскладки нет в списке, отказ DBus, ошибка
            // qdbus6/gdbus) может означать устаревший список раскладок —
            // сбрасываем кэш, чтобы следующий вызов получил свежие данные.
            *self.layouts_cache.lock() = None;
            return Err(error);
        }
        Ok(())
    }
}

impl KdeLayoutController {
    fn try_switch_to(&self, layout: Layout) -> Result<()> {
        let layouts = self.query_layouts()?;
        let index = raw_index_for_layout(&layouts, &layout).with_context(|| {
            format!(
                "requested layout {} is not configured (supported) in KDE",
                layout.as_code()
            )
        })?;

        if self.try_set_layout_zbus(index)? {
            return Ok(());
        }

        command_set_layout(&self.service, index)
    }

    fn query_layout_index(&self) -> Result<usize> {
        if let Some(index) = self.try_query_layout_index_zbus()? {
            return Ok(index);
        }

        command_query_layout_index(&self.service)
    }

    fn query_layouts(&self) -> Result<Vec<Option<Layout>>> {
        let now = Instant::now();
        let cached = {
            let guard = self.layouts_cache.lock();
            if let Some((filled_at, layouts)) = guard.as_ref() {
                cache_fresh(Some(*filled_at), now).then(|| layouts.clone())
            } else {
                None
            }
        };
        if let Some(layouts) = cached {
            return Ok(layouts);
        }

        let layouts = if let Some(layouts) = self.try_query_layouts_zbus()? {
            layouts
        } else {
            command_query_layouts(&self.service)?
        };

        *self.layouts_cache.lock() = Some((Instant::now(), layouts.clone()));
        Ok(layouts)
    }

    fn try_query_layout_index_zbus(&self) -> Result<Option<usize>> {
        let Some(proxy) = self.proxy()? else {
            return Ok(None);
        };

        let index: u32 = proxy
            .call("getLayout", &())
            .context("failed to call KDE getLayout over DBus")?;
        Ok(Some(index as usize))
    }

    fn try_query_layouts_zbus(&self) -> Result<Option<Vec<Option<Layout>>>> {
        let Some(proxy) = self.proxy()? else {
            return Ok(None);
        };

        let layouts: Vec<(String, String, String)> = proxy
            .call("getLayoutsList", &())
            .context("failed to call KDE getLayoutsList over DBus")?;
        // Сырой порядок KDE сохраняется как есть: неподдерживаемые раскладки
        // становятся None на своей позиции, а не вырезаются (иначе индексы
        // getLayout/setLayout сдвигаются).
        let parsed: Vec<Option<Layout>> = layouts
            .into_iter()
            .map(|(code, _, _)| parse_layout_code(&code))
            .collect();

        if parsed.is_empty() {
            bail!("KDE DBus returned no layouts");
        }

        Ok(Some(parsed))
    }

    fn try_set_layout_zbus(&self, index: usize) -> Result<bool> {
        let Some(proxy) = self.proxy()? else {
            return Ok(false);
        };

        let result: bool = proxy
            .call("setLayout", &(index as u32))
            .context("failed to call KDE setLayout over DBus")?;
        if !result {
            bail!("KDE DBus setLayout returned false");
        }
        Ok(true)
    }

    fn proxy(&self) -> Result<Option<Proxy<'_>>> {
        let Some(connection) = &self.connection else {
            return Ok(None);
        };

        let proxy = Proxy::new(connection, self.service.as_str(), KDE_PATH, KDE_INTERFACE)
            .context("failed to create KDE keyboard DBus proxy")?;
        Ok(Some(proxy))
    }
}

fn command_query_layout_index(service: &str) -> Result<usize> {
    if crate::command_exists("qdbus6") {
        let output = run_layout_command_shared(
            &["qdbus6", service, KDE_PATH, "getLayout"],
            "failed to call qdbus6 getLayout",
        )?;

        if output.exit != Some(0) {
            bail!("qdbus6 getLayout failed: {}", output.stderr.trim());
        }

        return output
            .stdout
            .trim()
            .parse::<usize>()
            .context("failed to parse qdbus6 getLayout output");
    }

    let output = run_layout_command_shared(
        &[
            "gdbus",
            "call",
            "--session",
            "--dest",
            service,
            "--object-path",
            KDE_PATH,
            "--method",
            "org.kde.KeyboardLayouts.getLayout",
        ],
        "failed to call gdbus getLayout",
    )?;

    if output.exit != Some(0) {
        bail!("gdbus getLayout failed: {}", output.stderr.trim());
    }

    parse_gdbus_layout_index(&output.stdout)
}

fn command_query_layouts(service: &str) -> Result<Vec<Option<Layout>>> {
    if crate::command_exists("qdbus6") {
        let output = run_layout_command_shared(
            &["qdbus6", "--literal", service, KDE_PATH, "getLayoutsList"],
            "failed to call qdbus6 getLayoutsList",
        )?;

        if output.exit != Some(0) {
            bail!("qdbus6 getLayoutsList failed: {}", output.stderr.trim());
        }

        return parse_qdbus_layouts(&output.stdout);
    }

    let output = run_layout_command_shared(
        &[
            "gdbus",
            "call",
            "--session",
            "--dest",
            service,
            "--object-path",
            KDE_PATH,
            "--method",
            "org.kde.KeyboardLayouts.getLayoutsList",
        ],
        "failed to call gdbus getLayoutsList",
    )?;

    if output.exit != Some(0) {
        bail!("gdbus getLayoutsList failed: {}", output.stderr.trim());
    }

    parse_gdbus_layouts(&output.stdout)
}

fn command_set_layout(service: &str, index: usize) -> Result<()> {
    let index_str = index.to_string();
    if crate::command_exists("qdbus6") {
        let output = run_layout_command_shared(
            &["qdbus6", service, KDE_PATH, "setLayout", &index_str],
            "failed to call qdbus6 setLayout",
        )?;

        if output.exit != Some(0) {
            bail!("qdbus6 setLayout failed: {}", output.stderr.trim());
        }

        if output.stdout.trim() == "true" {
            return Ok(());
        }

        bail!(
            "qdbus6 setLayout returned unexpected output: {}",
            output.stdout.trim()
        );
    }

    let output = run_layout_command_shared(
        &[
            "gdbus",
            "call",
            "--session",
            "--dest",
            service,
            "--object-path",
            KDE_PATH,
            "--method",
            "org.kde.KeyboardLayouts.setLayout",
            &index_str,
        ],
        "failed to call gdbus setLayout",
    )?;

    if output.exit != Some(0) {
        bail!("gdbus setLayout failed: {}", output.stderr.trim());
    }

    if output.stdout.contains("true") {
        Ok(())
    } else {
        bail!(
            "gdbus setLayout returned unexpected output: {}",
            output.stdout.trim()
        )
    }
}

/// Результат лукапа сырого индекса KDE в сыром списке раскладок.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RawIndexLookup {
    Supported(Layout),
    /// Позиция существует, но раскладка движком не поддерживается.
    Unsupported,
    /// Позиция за пределами списка (кэш устарел — вызывающий обновляет).
    OutOfBounds,
}

fn layout_at_raw_index(raw_layouts: &[Option<Layout>], index: usize) -> RawIndexLookup {
    match raw_layouts.get(index) {
        Some(Some(layout)) => RawIndexLookup::Supported(layout.clone()),
        Some(None) => RawIndexLookup::Unsupported,
        None => RawIndexLookup::OutOfBounds,
    }
}

/// Сырая позиция поддерживаемой раскладки в списке KDE. Неподдерживаемая
/// (или отсутствующая) раскладка — ошибка, никогда «ближайший» индекс:
/// раньше компактный список после filter_map сдвигал индексы, и запрос RU
/// при [us, de, ru] переключал de.
fn raw_index_for_layout(raw_layouts: &[Option<Layout>], layout: &Layout) -> Result<usize> {
    raw_layouts
        .iter()
        .position(|candidate| candidate.as_ref() == Some(layout))
        .ok_or_else(|| {
            anyhow!(
                "layout {} is not a supported configured KDE layout",
                layout.as_code()
            )
        })
}

fn parse_layout_code(code: &str) -> Option<Layout> {
    match code {
        "us" | "en" | "en_US" => Some(Layout::EnUs),
        "ru" | "ru_RU" => Some(Layout::Ru),
        _ => None,
    }
}

fn parse_qdbus_layouts(raw: &str) -> Result<Vec<Option<Layout>>> {
    parse_layouts_between(raw, "Argument: (sss) \"", '"', "qdbus", parse_layout_code)
}

fn parse_gdbus_layouts(raw: &str) -> Result<Vec<Option<Layout>>> {
    parse_layouts_between(raw, "('", '\'', "gdbus", parse_layout_code)
}

fn parse_gdbus_layout_index(raw: &str) -> Result<usize> {
    let marker = "uint32 ";
    let Some(index) = raw.find(marker) else {
        bail!(
            "failed to parse layout index from gdbus output: {}",
            raw.trim()
        );
    };

    let rest = &raw[index + marker.len()..];
    let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        bail!(
            "failed to parse layout index from gdbus output: {}",
            raw.trim()
        );
    }

    digits
        .parse::<usize>()
        .context("failed to parse KDE layout index")
}

#[cfg(test)]
mod tests {
    use super::{
        cache_fresh, layout_at_raw_index, parse_gdbus_layout_index, parse_gdbus_layouts,
        parse_qdbus_layouts, raw_index_for_layout, RawIndexLookup, LAYOUT_CACHE_TTL,
    };
    use myswitcher_core::Layout;
    use std::time::{Duration, Instant};

    #[test]
    fn kde_cache_ttl_gate() {
        let t0 = Instant::now();
        // Пустой кэш несвеж всегда.
        assert!(!cache_fresh(None, t0));
        // Сразу после заполнения — свеж.
        assert!(cache_fresh(Some(t0), t0));
        assert!(cache_fresh(Some(t0), t0 + Duration::from_millis(999)));
        // На границе TTL и позже — протух (перечитывание списка).
        assert!(!cache_fresh(Some(t0), t0 + LAYOUT_CACHE_TTL));
        assert!(!cache_fresh(Some(t0), t0 + Duration::from_millis(1500)));
    }

    #[test]
    fn parses_qdbus_layouts() {
        let layouts = parse_qdbus_layouts(
            "[Argument: a(sss) {[Argument: (sss) \"us\", \"\", \"English\"], [Argument: (sss) \"ru\", \"\", \"Russian\"]}]",
        )
        .expect("qdbus layouts");
        assert_eq!(layouts, vec![Some(Layout::EnUs), Some(Layout::Ru)]);
    }

    #[test]
    fn parses_gdbus_layouts() {
        let layouts = parse_gdbus_layouts("([('us', '', 'English'), ('ru', '', 'Russian')],)")
            .expect("gdbus layouts");
        assert_eq!(layouts, vec![Some(Layout::EnUs), Some(Layout::Ru)]);
    }

    #[test]
    fn raw_indices_are_preserved_with_unsupported_layouts() {
        // [us, de, ru]: сырые индексы KDE — us=0, de=1, ru=2. Компактный
        // список после filter_map давал ru индекс 1 (= реальный de).
        let layouts = parse_gdbus_layouts(
            "([('us', '', 'English'), ('de', '', 'German'), ('ru', '', 'Russian')],)",
        )
        .expect("gdbus layouts with de");
        assert_eq!(layouts, vec![Some(Layout::EnUs), None, Some(Layout::Ru)]);

        assert_eq!(raw_index_for_layout(&layouts, &Layout::EnUs).unwrap(), 0);
        assert_eq!(raw_index_for_layout(&layouts, &Layout::Ru).unwrap(), 2);

        // Запрос неподдерживаемой раскладки — явная ошибка, не переключение
        // на соседнюю.
        assert!(raw_index_for_layout(&layouts, &Layout::Other("de".to_string())).is_err());

        // Текущая раскладка по сырому индексу: 1 — неподдерживаемая de.
        assert_eq!(
            layout_at_raw_index(&layouts, 2),
            RawIndexLookup::Supported(Layout::Ru)
        );
        assert_eq!(
            layout_at_raw_index(&layouts, 1),
            RawIndexLookup::Unsupported
        );
        assert_eq!(
            layout_at_raw_index(&layouts, 3),
            RawIndexLookup::OutOfBounds
        );

        // Тот же сырой порядок через qdbus-парсер.
        let qdbus_layouts = parse_qdbus_layouts(
            "[Argument: a(sss) {[Argument: (sss) \"us\", \"\", \"English\"], [Argument: (sss) \"de\", \"\", \"German\"], [Argument: (sss) \"ru\", \"\", \"Russian\"]}]",
        )
        .expect("qdbus layouts with de");
        assert_eq!(qdbus_layouts, layouts);
        assert_eq!(
            raw_index_for_layout(&qdbus_layouts, &Layout::Ru).unwrap(),
            2
        );
    }

    #[test]
    fn parses_gdbus_layout_index() {
        let index = parse_gdbus_layout_index("(uint32 1,)").expect("layout index");
        assert_eq!(index, 1);
    }
}
