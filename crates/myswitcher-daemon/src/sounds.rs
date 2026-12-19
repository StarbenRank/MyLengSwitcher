//! Звук автозамены (T2.6).
//!
//! Плеер выбирается один раз за жизнь процесса по PATH (первый доступный:
//! paplay, pw-play, aplay, canberra-gtk-play) и запускается через
//! `std::process::Command::spawn` без ожидания завершения. Ошибки
//! воспроизведения возвращаются вызывающему — демон пишет их тихо в
//! `last_error` и продолжает обработку ввода.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc, OnceLock},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use myswitcher_config::SoundConfig;
use tracing::debug;

/// Имя дефолтного поставляемого звука (ищется в [`default_sound_dirs`]).
const DEFAULT_SOUND_FILE_NAME: &str = "switch.wav";

/// Поддерживаемые внешние плееры.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerKind {
    Paplay,
    PwPlay,
    Aplay,
    CanberraGtkPlay,
}

impl PlayerKind {
    /// Порядок приоритета выбора (задача T2.6).
    pub const ALL: [PlayerKind; 4] = [
        PlayerKind::Paplay,
        PlayerKind::PwPlay,
        PlayerKind::Aplay,
        PlayerKind::CanberraGtkPlay,
    ];

    pub fn binary(self) -> &'static str {
        match self {
            PlayerKind::Paplay => "paplay",
            PlayerKind::PwPlay => "pw-play",
            PlayerKind::Aplay => "aplay",
            PlayerKind::CanberraGtkPlay => "canberra-gtk-play",
        }
    }
}

/// Выбирает первый доступный плеер по порядку приоритета; `available` —
/// предикат доступности бинарника (для тестов подставляется мок).
pub fn select_player(available: impl Fn(&str) -> bool) -> Option<PlayerKind> {
    PlayerKind::ALL
        .into_iter()
        .find(|player| available(player.binary()))
}

/// Доступность бинарника: найден в PATH, это файл с правом исполнения.
fn is_available_in_path(binary: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| {
        let candidate = dir.join(binary);
        candidate.is_file()
            && fs::metadata(&candidate)
                .map(|meta| meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    })
}

/// Плеер разрешается один раз за жизнь процесса: PATH демона не меняется,
/// а выбор не зависит от конфига (переживает ReloadConfig).
fn cached_player() -> Option<PlayerKind> {
    static PLAYER: OnceLock<Option<PlayerKind>> = OnceLock::new();
    *PLAYER.get_or_init(|| {
        let player = select_player(is_available_in_path);
        debug!(
            "switch sound player: {}",
            player
                .map(PlayerKind::binary)
                .unwrap_or("none found in PATH")
        );
        player
    })
}

/// Каталоги поиска дефолтного `switch.wav`: предки рабочего каталога и
/// исполняемого файла (`assets/sounds`, `share/myswitcher/sounds`) и
/// системный путь установки — та же цепочка, что у словарей (lexicon.rs).
pub fn default_sound_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };

    let assets_suffix = Path::new("assets/sounds");
    if let Ok(current_dir) = env::current_dir() {
        for ancestor in current_dir.ancestors() {
            push(ancestor.join(assets_suffix));
        }
    }
    if let Ok(current_exe) = env::current_exe() {
        if let Some(exe_dir) = current_exe.parent() {
            for ancestor in exe_dir.ancestors() {
                push(ancestor.join(assets_suffix));
                push(ancestor.join("share/myswitcher/sounds"));
            }
        }
    }
    push(PathBuf::from("/usr/share/myswitcher/sounds"));
    dirs
}

/// Резолвит файл звука: кастомный `sounds.sound_path` имеет приоритет
/// (пустая строка, как и `dict_path`, отключает кастом; относительные пути
/// якорятся к `data_dir`); иначе дефолтный `switch.wav` ищется по `dirs`.
/// Отсутствующий кастомный файл возвращается как есть — ошибка проявится
/// при воспроизведении и уйдёт тихо в `last_error`.
pub fn resolve_sound_file(
    config: &SoundConfig,
    data_dir: &Path,
    dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(custom) = config.sound_path.as_deref() {
        if !custom.as_os_str().is_empty() {
            let path = if custom.is_absolute() {
                custom.to_path_buf()
            } else {
                data_dir.join(custom)
            };
            return Some(path);
        }
    }
    dirs.iter()
        .map(|dir| dir.join(DEFAULT_SOUND_FILE_NAME))
        .find(|candidate| candidate.is_file())
}

/// Минимальная проверка wav: RIFF/WAVE-магия и наличие чанков `fmt ` и
/// `data` (формат-agnostic: PCM и WAVE_FORMAT_EXTENSIBLE проходят).
pub fn is_valid_wav(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return false;
    }

    let (mut fmt_chunk, mut data_chunk) = (false, false);
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(
            bytes[offset + 4..offset + 8]
                .try_into()
                .expect("slice of 4 bytes"),
        ) as usize;
        if id == b"fmt " {
            fmt_chunk = true;
        }
        if id == b"data" {
            data_chunk = true;
        }
        if fmt_chunk && data_chunk {
            return true;
        }
        // Чанки RIFF выровнены по 2 байтам (odd size дополняется паддингом).
        let advance = 8 + size + (size % 2);
        let Some(next) = offset.checked_add(advance) else {
            return false;
        };
        offset = next;
    }
    fmt_chunk && data_chunk
}

/// Команда плеера с громкостью (`volume` 0-100). Семантика громкости у
/// плееров разная: paplay — линейная 0..65536 (65536 = 100%), pw-play —
/// множитель 0..1.0, canberra-gtk-play — дБ (0 дБ = норма), у aplay опции
/// громкости нет.
pub(crate) fn build_command(player: PlayerKind, sound_file: &Path, volume: u8) -> Command {
    let volume = volume.min(100);
    let mut command = Command::new(player.binary());
    match player {
        PlayerKind::Paplay => {
            let linear = u32::from(volume) * 65536 / 100;
            command.arg(format!("--volume={linear}"));
        }
        PlayerKind::PwPlay => {
            command.arg(format!("--volume={:.3}", f64::from(volume) / 100.0));
        }
        PlayerKind::CanberraGtkPlay => {
            let db = if volume == 0 {
                -60.0
            } else {
                20.0 * (f64::from(volume) / 100.0).log10()
            };
            command.arg(format!("--volume={db:.1}"));
        }
        PlayerKind::Aplay => {}
    }
    command.arg(sound_file);
    // Вывод плеера не должен попадать в журнал демона.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Тестовый хук: подменяет spawn плеера произвольной командой (без аудио).
#[cfg(test)]
static SPAWN_OVERRIDE_FOR_TESTS: std::sync::Mutex<Option<Command>> = std::sync::Mutex::new(None);

/// Записывает тестовую команду для следующего вызова [`play`].
#[cfg(test)]
pub(crate) fn override_spawn_for_tests(command: Command) {
    *SPAWN_OVERRIDE_FOR_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(command);
}

/// Тестовый счётчик запусков reaper-воркера (F17): проверяет, что на процесс
/// создаётся не более одного потока-reaper'а.
#[cfg(test)]
static REAPER_SPAWN_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Тестовый хук: сколько раз в процессе стартовал reaper-воркер.
#[cfg(test)]
pub(crate) fn reaper_spawn_count_for_tests() -> usize {
    REAPER_SPAWN_COUNT.load(std::sync::atomic::Ordering::SeqCst)
}

/// L1: интервал опроса незавершённых детей reaper-воркером.
const REAPER_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// L1: максимальное время жизни одного плеера. Зависший аудио-процесс
/// убивается и перерисовывается по дедлайну, иначе один залипший ребёнок
/// блокировал бы reaper и очередь зомби/хендлов навсегда.
const SOUND_PLAYER_MAX_LIFETIME: Duration = Duration::from_secs(10);

/// L1: ребёнок в очереди reaper'а вместе со временем старта.
struct PendingChild {
    child: Child,
    started: Instant,
}

impl PendingChild {
    fn new(child: Child) -> Self {
        Self {
            child,
            started: Instant::now(),
        }
    }
}

/// L1: неблокирующий шаг reaper'а: завершившиеся дети перерисовываются,
/// зависшие (старше `max_lifetime`) убиваются и перерисовываются, остальные
/// остаются в очереди. Один залипший плеер больше не блокирует остальные.
fn reap_finished_or_stuck(pending: &mut Vec<PendingChild>, max_lifetime: Duration) {
    pending.retain_mut(|item| match item.child.try_wait() {
        Ok(Some(_status)) => false,
        Ok(None) if item.started.elapsed() >= max_lifetime => {
            let _ = item.child.kill();
            let _ = item.child.wait();
            false
        }
        Ok(None) => true,
        Err(_) => {
            let _ = item.child.kill();
            let _ = item.child.wait();
            false
        }
    });
}

/// F17: единственный долгоживущий reaper-воркер на процесс. Раньше каждый
/// проигранный звук создавал собственный короткоживущий поток-reaper; теперь
/// поток стартует один раз (OnceLock), а `spawn_detached` шлёт ему хендлы
/// детей через канал. L1: воркер не ждёт детей по очереди (один залипший
/// плеер блокировал бы все), а опрашивает очередь неблокирующе и убивает
/// зависших по дедлайну.
fn reaper_sender() -> Result<mpsc::Sender<std::process::Child>> {
    static REAPER: OnceLock<std::result::Result<mpsc::Sender<std::process::Child>, String>> =
        OnceLock::new();
    match REAPER.get_or_init(|| {
        #[cfg(test)]
        REAPER_SPAWN_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel::<std::process::Child>();
        thread::Builder::new()
            .name("switch-sound-reaper".to_string())
            .spawn(move || {
                let mut pending: Vec<PendingChild> = Vec::new();
                loop {
                    if pending.is_empty() {
                        match receiver.recv() {
                            Ok(child) => pending.push(PendingChild::new(child)),
                            // Все отправители умерли (в норме канал держит
                            // статический sender) — воркеру больше нечего ждать.
                            Err(_) => break,
                        }
                    }
                    while let Ok(child) = receiver.try_recv() {
                        pending.push(PendingChild::new(child));
                    }
                    reap_finished_or_stuck(&mut pending, SOUND_PLAYER_MAX_LIFETIME);
                    if !pending.is_empty() {
                        thread::sleep(REAPER_POLL_INTERVAL);
                    }
                }
            })
            .map(|_| sender)
            .map_err(|error| format!("failed to spawn switch-sound reaper thread: {error}"))
    }) {
        Ok(sender) => Ok(sender.clone()),
        Err(message) => anyhow::bail!("{message}"),
    }
}

/// Запускает плеер detached: поток ввода не ждёт завершения. Ребёнок
/// передаётся долгоживущему reaper-воркеру через канал (один поток на
/// процесс, F17) — без wait() каждый spawn оставлял бы зомби до завершения
/// демона.
fn spawn_detached(mut command: Command, player_label: &str) -> Result<()> {
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn sound player {player_label}"))?;
    let sender = match reaper_sender() {
        Ok(sender) => sender,
        Err(error) => {
            // Reaper не поднялся: не оставляем зомби-ребёнка.
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };
    if let Err(error) = sender.send(child) {
        let mut child = error.0;
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("switch-sound reaper worker is gone");
    }
    Ok(())
}

/// Проигрывает звук автозамены, если он включён (`sounds.enabled`); иначе —
/// no-op. Не блокирует поток ввода. Ошибки (нет плеера/файла, spawn не
/// удался) возвращаются вызывающему для тихой записи в `last_error`.
pub fn play(config: &SoundConfig, data_dir: &Path) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }

    #[cfg(test)]
    {
        let overridden = SPAWN_OVERRIDE_FOR_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(command) = overridden {
            return spawn_detached(command, "test");
        }
    }

    let Some(player) = cached_player() else {
        anyhow::bail!(
            "no switch-sound player in PATH (looked for: {})",
            PlayerKind::ALL
                .iter()
                .map(|player| player.binary())
                .collect::<Vec<_>>()
                .join(", ")
        );
    };

    let dirs = default_sound_dirs();
    let Some(sound_file) = resolve_sound_file(config, data_dir, &dirs) else {
        anyhow::bail!(
            "switch sound file {DEFAULT_SOUND_FILE_NAME} not found in default locations (set sounds.sound_path)"
        );
    };
    if !sound_file.is_file() {
        anyhow::bail!("switch sound file {} does not exist", sound_file.display());
    }
    if !is_valid_wav(&sound_file) {
        anyhow::bail!(
            "switch sound file {} is not a valid RIFF/WAVE file",
            sound_file.display()
        );
    }

    let command = build_command(player, &sound_file, config.volume);
    spawn_detached(command, player.binary())
}

#[cfg(test)]
mod tests {
    use super::{
        build_command, default_sound_dirs, is_available_in_path, is_valid_wav,
        override_spawn_for_tests, play, reap_finished_or_stuck, reaper_spawn_count_for_tests,
        resolve_sound_file, select_player, spawn_detached, PendingChild, PlayerKind,
    };
    use myswitcher_config::SoundConfig;
    use std::{
        ffi::OsStr,
        path::{Path, PathBuf},
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    fn args_of(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn select_player_prefers_paplay_when_everything_is_available() {
        let selected = select_player(|binary| {
            PlayerKind::ALL
                .iter()
                .any(|player| player.binary() == binary)
        });
        assert_eq!(selected, Some(PlayerKind::Paplay));
    }

    #[test]
    fn select_player_falls_back_in_priority_order() {
        // Только pw-play, aplay и canberra доступы.
        let available = ["pw-play", "aplay", "canberra-gtk-play"];
        let selected = select_player(|binary| available.contains(&binary));
        assert_eq!(selected, Some(PlayerKind::PwPlay));

        // Только aplay и canberra.
        let available = ["aplay", "canberra-gtk-play"];
        assert_eq!(
            select_player(|binary| available.contains(&binary)),
            Some(PlayerKind::Aplay)
        );

        // Только canberra.
        let available = ["canberra-gtk-play"];
        assert_eq!(
            select_player(|binary| available.contains(&binary)),
            Some(PlayerKind::CanberraGtkPlay)
        );
    }

    #[test]
    fn select_player_returns_none_without_players() {
        assert_eq!(select_player(|_binary| false), None);
    }

    #[test]
    fn path_probe_detects_real_and_missing_binaries() {
        assert!(is_available_in_path("sh"));
        assert!(!is_available_in_path("definitely-not-a-binary-xyz-t2.6"));
    }

    #[test]
    fn custom_sound_path_wins_over_default() {
        let config = SoundConfig {
            sound_path: Some(PathBuf::from("/tmp/custom-click.wav")),
            ..SoundConfig::default()
        };
        assert_eq!(
            resolve_sound_file(
                &config,
                Path::new("/data"),
                &[PathBuf::from("/repo/assets/sounds")]
            ),
            Some(PathBuf::from("/tmp/custom-click.wav"))
        );
    }

    #[test]
    fn relative_sound_path_anchors_to_data_dir() {
        let config = SoundConfig {
            sound_path: Some(PathBuf::from("sounds/click.wav")),
            ..SoundConfig::default()
        };
        assert_eq!(
            resolve_sound_file(&config, Path::new("/data"), &[]),
            Some(PathBuf::from("/data/sounds/click.wav"))
        );
    }

    #[test]
    fn empty_sound_path_falls_back_to_default_search() {
        let config = SoundConfig {
            sound_path: Some(PathBuf::from("")),
            ..SoundConfig::default()
        };
        // Ни один каталог не содержит switch.wav — резолвер вернёт None.
        assert_eq!(resolve_sound_file(&config, Path::new("/data"), &[]), None);

        // Первый каталог, где switch.wav реально лежит, выигрывает.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let sounds_dir = temp.path().join("assets/sounds");
        std::fs::create_dir_all(&sounds_dir).expect("failed to create fixture dir");
        let wav = sounds_dir.join("switch.wav");
        std::fs::write(&wav, b"fixture").expect("failed to write fixture");
        assert_eq!(
            resolve_sound_file(&config, Path::new("/data"), &[sounds_dir]),
            Some(wav)
        );
    }

    #[test]
    fn missing_sound_path_config_returns_none_without_dirs() {
        let config = SoundConfig::default();
        assert_eq!(resolve_sound_file(&config, Path::new("/data"), &[]), None);
    }

    #[test]
    fn default_sound_dirs_cover_cwd_exe_and_system_prefix() {
        let dirs = default_sound_dirs();
        assert!(
            dirs.iter().any(|dir| dir.ends_with("assets/sounds")),
            "asset chain must be searched: {dirs:?}"
        );
        assert!(
            dirs.iter()
                .any(|dir| dir.ends_with("share/myswitcher/sounds")),
            "packaged prefix must be searched: {dirs:?}"
        );
        assert!(dirs.contains(&PathBuf::from("/usr/share/myswitcher/sounds")));
        // Каталоги не дублируются.
        let mut sorted = dirs.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), dirs.len());
    }

    #[test]
    fn volume_flags_map_to_player_syntax() {
        let file = Path::new("/sounds/switch.wav");

        // paplay: линейная громкость 0..65536; 70% -> 45875.
        let command = build_command(PlayerKind::Paplay, file, 70);
        assert_eq!(command.get_program(), OsStr::new("paplay"));
        assert_eq!(args_of(&command), ["--volume=45875", "/sounds/switch.wav"]);

        let command = build_command(PlayerKind::Paplay, file, 100);
        assert_eq!(args_of(&command), ["--volume=65536", "/sounds/switch.wav"]);

        // pw-play: множитель 0..1.0.
        let command = build_command(PlayerKind::PwPlay, file, 70);
        assert_eq!(args_of(&command), ["--volume=0.700", "/sounds/switch.wav"]);

        // canberra-gtk-play: дБ, 0 дБ = 100%; 50% -> -6.0 дБ.
        let command = build_command(PlayerKind::CanberraGtkPlay, file, 50);
        assert_eq!(args_of(&command), ["--volume=-6.0", "/sounds/switch.wav"]);
        let command = build_command(PlayerKind::CanberraGtkPlay, file, 100);
        assert_eq!(args_of(&command), ["--volume=0.0", "/sounds/switch.wav"]);

        // aplay: опции громкости нет.
        let command = build_command(PlayerKind::Aplay, file, 70);
        assert_eq!(args_of(&command), ["/sounds/switch.wav"]);
    }

    #[test]
    fn volume_is_clamped_to_100() {
        let command = build_command(PlayerKind::Paplay, Path::new("/x.wav"), 200);
        assert_eq!(args_of(&command), ["--volume=65536", "/x.wav"]);
    }

    #[test]
    fn bundled_switch_wav_exists_and_is_valid_riff() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds/switch.wav");
        assert!(path.is_file(), "{} must exist", path.display());
        assert!(
            is_valid_wav(&path),
            "{} must be a valid RIFF/WAVE file",
            path.display()
        );

        // Заголовок: RIFF....WAVE + fmt-чанк PCM (tag 1).
        let bytes = std::fs::read(&path).expect("failed to read bundled wav");
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        let fmt_tag = u16::from_le_bytes([bytes[20], bytes[21]]);
        assert_eq!(fmt_tag, 1, "bundled sound must be plain PCM");
    }

    #[test]
    fn is_valid_wav_rejects_garbage() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let garbage = temp.path().join("garbage.wav");
        std::fs::write(&garbage, b"not a wav file at all").expect("failed to write fixture");
        assert!(!is_valid_wav(&garbage));

        // RIFF-заголовок без data-чанка — не валидный wav.
        let header_only = temp.path().join("header.wav");
        std::fs::write(
            &header_only,
            b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00",
        )
        .expect("failed to write fixture");
        assert!(!is_valid_wav(&header_only));
    }

    #[test]
    fn spawn_detached_runs_and_reaps_child() {
        // "true" завершается мгновенно: reaper-поток подчищает ребёнка.
        spawn_detached(Command::new("true"), "true").expect("spawn must succeed");
        spawn_detached(Command::new("definitely-not-a-binary-xyz-t2.6"), "missing")
            .expect_err("missing binary must fail spawn");
    }

    // F17: три проигранных звука подряд не плодят reaper-потоки — на процесс
    // создаётся ровно один долгоживущий воркер (счётчик в reaper_sender).
    #[test]
    fn f17_single_reaper_thread() {
        let config = SoundConfig {
            enabled: true,
            ..SoundConfig::default()
        };
        let before = reaper_spawn_count_for_tests();
        for attempt in 0..3 {
            override_spawn_for_tests(Command::new("true"));
            play(&config, Path::new("/data"))
                .unwrap_or_else(|error| panic!("play #{attempt} failed: {error:#}"));
        }
        let after = reaper_spawn_count_for_tests();
        assert!(
            after <= 1,
            "at most one reaper thread per process, spawned {after}"
        );
        assert!(
            after >= before,
            "reaper spawn counter must not decrease ({before} -> {after})"
        );
        if before == 0 {
            assert_eq!(
                after, 1,
                "three plays must spawn the single reaper thread once"
            );
        } else {
            assert_eq!(
                after, before,
                "additional plays must reuse the long-lived reaper worker"
            );
        }
    }

    // L1: ребёнок с истёкшим дедлайном убивается и перерисовывается, а не
    // блокирует reaper навсегда.
    #[test]
    fn l1_stuck_player_is_killed_and_reaped_after_deadline() {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("stuck player stub must spawn");
        let pid = child.id();
        let started = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .unwrap_or_else(Instant::now);
        let mut pending = vec![PendingChild { child, started }];
        reap_finished_or_stuck(&mut pending, Duration::from_secs(1));
        assert!(pending.is_empty(), "stuck player must leave the queue");
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "stuck player must be killed and reaped (pid {pid})"
        );
    }

    // L1: завершившийся ребёнок перерисовывается, очередь опустошается.
    #[test]
    fn l1_finished_player_is_reaped() {
        let child = Command::new("true").spawn().expect("stub must spawn");
        let mut pending = vec![PendingChild {
            child,
            started: Instant::now(),
        }];
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pending.is_empty() {
            assert!(Instant::now() < deadline, "finished player was never reaped");
            reap_finished_or_stuck(&mut pending, Duration::from_secs(60));
            if !pending.is_empty() {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
