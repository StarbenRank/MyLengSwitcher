# Crash Recovery Manager

## Overview

The Crash Recovery Manager is a subsystem of MySwitcher daemon that provides automatic state persistence and recovery capabilities. It ensures that the daemon can recover its previous state after an unexpected crash or termination, minimizing data loss and maintaining continuity of operation.

## Architecture

### Components

1. **CrashRecoveryManager** - Main manager responsible for saving, loading, and clearing crash state
2. **CrashState** - Data structure containing the complete daemon state snapshot
3. **CrashStats** - Statistics tracked for diagnostics and recovery analysis

### Data Flow

```
┌─────────────────┐     ┌──────────────────┐     ┌─────────────────┐
│  DaemonApp      │────▶│ CrashRecovery    │────▶│ crash_state.json│
│  (state)        │     │ Manager          │     │ (disk)          │
└─────────────────┘     └──────────────────┘     └─────────────────┘
                              │
                              ▼
                       Periodic Save
                       (every 5 sec)
```

## File Format

The crash state is stored as JSON at `~/.local/state/myswitcher/crash_state.json`:

```json
{
  "timestamp": "2024-01-15T10:30:00Z",
  "active_layout": "en_us",
  "auto_switch_enabled": true,
  "current_token": "",
  "backend_name": "evdev",
  "stats": {
    "total_corrections": 100,
    "total_keystrokes": 5000,
    "false_positives": 5,
    "uptime_seconds": 3600
  }
}
```

### Fields

| Field | Type | Description |
|-------|------|-------------|
| `timestamp` | ISO 8601 datetime | When the state was last saved |
| `active_layout` | Layout enum | Active keyboard layout (en_us/ru_ru) |
| `auto_switch_enabled` | boolean | Whether automatic switching was enabled |
| `current_token` | string | Token being processed (if any) |
| `backend_name` | string | Name of the active backend |
| `stats.total_corrections` | u64 | Total corrections made |
| `stats.total_keystrokes` | u64 | Total keystrokes processed |
| `stats.false_positives` | u64 | False positive corrections |
| `stats.uptime_seconds` | u64 | Daemon uptime in seconds |

## Operation

### Startup

1. On startup, the daemon checks for the presence of `crash_state.json`
2. If found, a warning is logged indicating a previous crash
3. Crash statistics are displayed for diagnostics
4. The crash state file is **not** automatically loaded (state is rebuilt from config)
5. The file remains for manual inspection until graceful shutdown

### Periodic Saving

- State is saved every **5 seconds** via a background Tokio task
- Saving is asynchronous and non-blocking
- Errors during save are logged but don't interrupt daemon operation
- The periodic save task is aborted on shutdown

### Graceful Shutdown

On SIGINT, SIGTERM, or Ctrl+C:

1. Backend processing is stopped
2. Final state is persisted to regular storage (learning.json, stats.json)
3. **Crash state is cleared** to prevent false crash detection
4. IPC server is aborted
5. Socket file is removed
6. Shutdown completion is logged

### Crash Scenario

If the daemon crashes (segfault, panic, kill -9):

1. The `Drop` implementation may not execute
2. Crash state file remains on disk
3. Next startup detects the crash and logs warning
4. User can inspect the crash state for diagnostics
5. Daemon continues with normal initialization

## API Reference

### CrashRecoveryManager

```rust
pub struct CrashRecoveryManager {
    // Internal fields
}

impl CrashRecoveryManager {
    /// Create a new manager with the given state directory
    pub fn new(state_dir: PathBuf) -> Self;
    
    /// Save daemon state to crash state file
    pub fn save_state(&self, state: &CrashState) -> Result<()>;
    
    /// Check if crash state file exists
    pub fn has_crash_state(&self) -> Result<bool>;
    
    /// Load crash state from disk
    pub fn load_crash_state(&self) -> Result<Option<CrashState>>;
    
    /// Clear crash state file
    pub fn clear_crash_state(&self) -> Result<()>;
}
```

### CrashState

```rust
pub struct CrashState {
    pub timestamp: DateTime<Utc>,
    pub active_layout: Layout,
    pub auto_switch_enabled: bool,
    pub current_token: String,
    pub backend_name: String,
    pub stats: CrashStats,
}
```

### CrashStats

```rust
pub struct CrashStats {
    pub total_corrections: u64,
    pub total_keystrokes: u64,
    pub false_positives: u64,
    pub uptime_seconds: u64,
}
```

## Integration

### In main.rs

```rust
// Initialize crash recovery manager
let crash_manager = CrashRecoveryManager::new(paths.state_dir.clone());

// Check for previous crash
if crash_manager.has_crash_state()? {
    if let Some(crash_state) = crash_manager.load_crash_state()? {
        warn!("crash detected: {}", crash_state.timestamp);
    }
}

// Start periodic saving
let save_handle = tokio::spawn(async move {
    let mut interval = time::interval(Duration::from_secs(5));
    loop {
        interval.tick().await;
        app.lock().save_crash_state(&crash_manager)?;
    }
});

// On shutdown - clear crash state
crash_manager.clear_crash_state()?;
save_handle.abort();
```

### In DaemonApp

```rust
pub fn save_crash_state(&self, manager: &CrashRecoveryManager) -> Result<()> {
    let state = CrashState {
        timestamp: Utc::now(),
        active_layout: self.active_layout,
        auto_switch_enabled: self.auto_switch,
        current_token: String::new(),
        backend_name: self.backend_name.clone(),
        stats: CrashStats {
            total_corrections: self.stats.snapshot().total_corrections,
            total_keystrokes: self.stats.snapshot().total_keystrokes,
            false_positives: self.stats.snapshot().false_positives,
            uptime_seconds: self.stats.snapshot().uptime_seconds,
        },
    };
    manager.save_state(&state)
}
```

## Debugging

### Manual Inspection

```bash
# View crash state
cat ~/.local/state/myswitcher/crash_state.json | jq

# Check if crash state exists
test -f ~/.local/state/myswitcher/crash_state.json && echo "Crash state exists"

# Clear crash state manually
rm ~/.local/state/myswitcher/crash_state.json
```

### Log Messages

| Level | Message | Meaning |
|-------|---------|---------|
| WARN | `crash detected: previous session ended at...` | Previous session ended abnormally |
| INFO | `crash stats: corrections=...` | Statistics from crashed session |
| ERROR | `failed to save crash state: ...` | Periodic save failed |
| WARN | `failed to clear crash state on shutdown: ...` | Cleanup failed |

### Common Issues

**Issue: Crash state persists after normal shutdown**

- Check if SIGTERM/SIGINT was properly received
- Verify `Drop` implementation executed
- Check logs for "shutdown complete" message

**Issue: Frequent crash detection**

- Review logs for panic/crash reasons
- Check `uptime_seconds` - short uptime indicates instability
- Monitor `false_positives` for algorithm issues

**Issue: Save errors**

- Verify state directory permissions
- Check disk space
- Review filesystem health

## Testing

Run integration tests:

```bash
cargo test --workspace crash_recovery
```

Key test scenarios:

- State creation and serialization
- Save/load roundtrip
- Crash detection
- State clearing
- Concurrent access safety

## Performance Considerations

- **Save Interval**: 5 seconds balances data loss risk vs I/O overhead
- **Serialization**: JSON is human-readable but not optimal for performance
- **Async Saving**: Non-blocking to avoid impacting daemon responsiveness
- **File Size**: Typically <1KB, minimal I/O impact

## Security

- Crash state contains no sensitive data (no passwords, tokens, etc.)
- File permissions follow XDG state directory defaults
- No network transmission of crash data

## Future Enhancements

Potential improvements:

1. **Compressed storage** - Reduce file size for long sessions
2. **Incremental saves** - Only save changed state
3. **Crash analytics** - Aggregate crash data for pattern detection
4. **Auto-recovery** - Restore exact previous state on restart
5. **Multiple snapshots** - Keep history of recent states

## Related Documentation

- [Daemon Architecture](daemon-architecture.md)
- [Configuration Guide](configuration.md)
- [Debugging Guide](debugging.md)
