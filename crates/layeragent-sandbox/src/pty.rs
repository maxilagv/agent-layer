use super::*;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    sync::{Mutex, Weak, atomic::AtomicBool},
};

/// Live terminals one owner (one turn or activation) may hold at once.
const OWNER_TERMINALS: usize = 8;
/// Live terminals across every owner of this runtime.
const LIVE_TERMINALS: usize = 32;
/// Entries kept in the table, live or exited-but-unread. Exited terminals
/// are evicted first when the table is full.
const TABLE_ENTRIES: usize = 64;

type Table = Mutex<HashMap<String, Arc<Terminal>>>;

struct Terminal {
    owner: String,
    workspace: PathBuf,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    output: Mutex<VecDeque<u8>>,
    cancel: CancellationToken,
    /// Set by the watcher once the process is confirmed gone.
    exited: AtomicBool,
    /// Set by the reader once every byte of output is buffered.
    drained: AtomicBool,
    _guards: Mutex<Vec<Box<dyn std::any::Any + Send>>>,
}

impl Terminal {
    fn live(&self) -> bool {
        !self.exited.load(Ordering::Acquire)
    }
}

/// What a spawned terminal runs with besides its command.
struct Spawn {
    workspace: PathBuf,
    owner: String,
    max_output: usize,
    timeout: Duration,
    guards: Vec<Box<dyn std::any::Any + Send>>,
}

#[derive(Default, Clone)]
pub struct PtyManager {
    terminals: Arc<Table>,
}
impl PtyManager {
    pub fn start(
        &self,
        native: &NativeSandbox,
        request: ExecRequest,
        owner: String,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mut terminals = self
            .terminals
            .lock()
            .map_err(|_| anyhow::anyhow!("terminal lock poisoned"))?;
        admit(&mut terminals, &owner)?;
        let launch = native.confined_command(&request)?;
        let std_command = launch.command.as_std();
        let mut builder = CommandBuilder::new(std_command.get_program());
        builder.env_clear();
        for arg in std_command.get_args() {
            if arg != "--new-session" {
                builder.arg(arg);
            }
        }
        for (k, v) in std_command.get_envs() {
            if let Some(v) = v {
                builder.env(k, v);
            }
        }
        builder.env("TERM", "xterm-256color");
        self.spawn(
            &mut terminals,
            builder,
            Spawn {
                workspace: request
                    .workspace
                    .canonicalize()
                    .unwrap_or_else(|_| request.workspace.clone()),
                owner,
                max_output: request.policy.max_output_bytes,
                timeout: Duration::from_secs(request.policy.timeout_secs),
                guards: launch.guards,
            },
            cancel,
        )
    }

    /// Starts an already confined command. Callers hold the table lock and
    /// have admitted the owner.
    fn spawn(
        &self,
        terminals: &mut HashMap<String, Arc<Terminal>>,
        builder: CommandBuilder,
        spawn: Spawn,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let pair = portable_pty::native_pty_system().openpty(PtySize {
            rows: 24,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let child = pair.slave.spawn_command(builder)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let id = layeragent_protocol::new_id();
        let lifecycle = cancel.child_token();
        let terminal = Arc::new(Terminal {
            owner: spawn.owner,
            workspace: spawn.workspace,
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            child: Mutex::new(child),
            output: Mutex::new(VecDeque::new()),
            cancel: lifecycle.clone(),
            exited: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            _guards: Mutex::new(spawn.guards),
        });
        let read_state = terminal.clone();
        let maximum = spawn.max_output;
        std::thread::spawn(move || {
            let mut total = 0;
            let mut buffer = [0; 4096];
            while let Ok(n) = reader.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                total += n;
                if let Ok(mut output) = read_state.output.lock() {
                    output.extend(&buffer[..n]);
                    if output.len() > maximum {
                        output.truncate(maximum);
                    }
                }
                if total > maximum {
                    read_state.cancel.cancel();
                    break;
                }
            }
            read_state.drained.store(true, Ordering::Release);
        });
        let watch_state = terminal.clone();
        let table = Arc::downgrade(&self.terminals);
        let watch_id = id.clone();
        let timeout = spawn.timeout;
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            loop {
                if let Ok(mut child) = watch_state.child.lock()
                    && child.try_wait().ok().flatten().is_some()
                {
                    break;
                }
                if lifecycle.is_cancelled() || start.elapsed() >= timeout {
                    if let Ok(mut writer) = watch_state.writer.try_lock() {
                        let _ = writer.write_all(b"\x03");
                        let _ = writer.flush();
                    }
                    std::thread::sleep(Duration::from_millis(1500));
                    if let Ok(mut child) = watch_state.child.lock()
                        && child.try_wait().ok().flatten().is_none()
                    {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if let Ok(mut guards) = watch_state._guards.lock() {
                guards.clear();
            }
            let gone = watch_state
                .child
                .lock()
                .map(|mut child| child.try_wait().ok().flatten().is_some())
                .unwrap_or(false);
            if gone {
                watch_state.exited.store(true, Ordering::Release);
                // A killed or expired terminal has nothing left to report; one
                // that exited on its own stays until its output is read.
                if lifecycle.is_cancelled() {
                    forget(&table, &watch_id, &watch_state);
                }
            }
        });
        terminals.insert(id.clone(), terminal);
        Ok(json!({"pty_id":id,"rows":24,"cols":100}))
    }
    fn terminal(&self, id: &str, owner: &str) -> Result<Arc<Terminal>> {
        let terminals = self
            .terminals
            .lock()
            .map_err(|_| anyhow::anyhow!("terminal lock poisoned"))?;
        let terminal = terminals.get(id).context("terminal not found")?;
        ensure!(terminal.owner == owner, "terminal inaccessible");
        Ok(terminal.clone())
    }
    pub fn read(&self, id: &str, owner: &str) -> Result<Value> {
        let t = self.terminal(id, owner)?;
        // Observed before draining: once set, every byte is already buffered.
        let drained = t.drained.load(Ordering::Acquire);
        let bytes = t
            .output
            .lock()
            .map_err(|_| anyhow::anyhow!("output lock poisoned"))?
            .drain(..)
            .collect::<Vec<_>>();
        let status = t
            .child
            .lock()
            .map_err(|_| anyhow::anyhow!("child lock poisoned"))?
            .try_wait()?;
        if status.is_some() && drained {
            // This read returned the last output and the exit status.
            forget(&Arc::downgrade(&self.terminals), id, &t);
        }
        Ok(
            json!({"text":String::from_utf8_lossy(&bytes),"bytes_hex":hex::encode(&bytes),"exited":status.is_some(),"exit_code":status.map(|s|s.exit_code())}),
        )
    }
    pub fn write(&self, id: &str, owner: &str, text: &str) -> Result<Value> {
        ensure!(text.len() <= 16_384, "terminal input exceeds limit");
        let t = self.terminal(id, owner)?;
        let mut writer = t
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("writer lock poisoned"))?;
        writer.write_all(text.as_bytes())?;
        writer.flush()?;
        Ok(json!({"written":text.len()}))
    }
    pub fn resize(&self, id: &str, owner: &str, rows: u16, cols: u16) -> Result<Value> {
        ensure!(
            (1..=500).contains(&rows) && (1..=500).contains(&cols),
            "invalid terminal dimensions"
        );
        let t = self.terminal(id, owner)?;
        t.master
            .lock()
            .map_err(|_| anyhow::anyhow!("master lock poisoned"))?
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })?;
        Ok(json!({"resized":true}))
    }
    /// Stops a terminal. The watcher removes it once its process is gone, so
    /// [`Self::close_workspace`] still waits for a terminal being killed.
    pub fn kill(&self, id: &str, owner: &str) -> Result<Value> {
        let t = self.terminal(id, owner)?;
        t.cancel.cancel();
        if !t.live() {
            forget(&Arc::downgrade(&self.terminals), id, &t);
        }
        Ok(json!({"cancelled":true}))
    }
    /// Terminates every terminal working inside `root` and waits for each
    /// process to exit. Callers use this before mutating a directory that a
    /// terminal could otherwise rewrite concurrently. Blocking: run it off the
    /// async executor.
    pub fn close_workspace(&self, root: &Path) -> Result<()> {
        let root = root.canonicalize()?;
        let closing: Vec<Arc<Terminal>> = {
            let mut terminals = self
                .terminals
                .lock()
                .map_err(|_| anyhow::anyhow!("terminal lock poisoned"))?;
            let ids: Vec<String> = terminals
                .iter()
                .filter(|(_, t)| t.workspace.starts_with(&root) || root.starts_with(&t.workspace))
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| terminals.remove(id)).collect()
        };
        for terminal in closing {
            terminal.cancel.cancel();
            let mut child = terminal
                .child
                .lock()
                .map_err(|_| anyhow::anyhow!("child lock poisoned"))?;
            if child.try_wait()?.is_none() {
                // An exit racing this kill is fine; the wait below confirms it.
                let _ = child.kill();
            }
            child.wait()?;
        }
        Ok(())
    }
    pub fn close_owner(&self, owner: &str) {
        if let Ok(mut terminals) = self.terminals.lock() {
            terminals.retain(|_, terminal| {
                if terminal.owner == owner {
                    terminal.cancel.cancel();
                    false
                } else {
                    true
                }
            });
        }
    }
}

/// Admits one more terminal for `owner`, making room among exited entries.
fn admit(terminals: &mut HashMap<String, Arc<Terminal>>, owner: &str) -> Result<()> {
    let live = terminals.values().filter(|t| t.live()).count();
    ensure!(live < LIVE_TERMINALS, "terminal quota exhausted");
    let mine = terminals
        .values()
        .filter(|t| t.live() && t.owner == owner)
        .count();
    ensure!(
        mine < OWNER_TERMINALS,
        "terminal quota exhausted: kill a terminal you no longer need"
    );
    if terminals.len() >= TABLE_ENTRIES {
        terminals.retain(|_, t| t.live());
    }
    ensure!(terminals.len() < TABLE_ENTRIES, "terminal quota exhausted");
    Ok(())
}

/// Removes `id` if it still names `terminal`.
fn forget(table: &Weak<Table>, id: &str, terminal: &Arc<Terminal>) {
    if let Some(table) = table.upgrade()
        && let Ok(mut terminals) = table.lock()
        && terminals
            .get(id)
            .is_some_and(|entry| Arc::ptr_eq(entry, terminal))
    {
        terminals.remove(id);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // These tests start ordinary unconfined processes to exercise the
    // terminal table only; production terminals always go through `start`,
    // which confines the command first.
    fn spawn(manager: &PtyManager, owner: &str, workspace: &Path, script: &str) -> Result<String> {
        let mut builder = CommandBuilder::new("/bin/sh");
        builder.arg("-c");
        builder.arg(script);
        builder.cwd(workspace);
        let mut terminals = manager.terminals.lock().unwrap();
        admit(&mut terminals, owner)?;
        let started = manager.spawn(
            &mut terminals,
            builder,
            Spawn {
                workspace: workspace.canonicalize()?,
                owner: owner.into(),
                max_output: 64 * 1024,
                timeout: Duration::from_secs(60),
                guards: vec![],
            },
            CancellationToken::new(),
        )?;
        Ok(started["pty_id"].as_str().unwrap().to_string())
    }

    fn entries(manager: &PtyManager) -> usize {
        manager.terminals.lock().unwrap().len()
    }

    fn eventually(mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..200 {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    #[test]
    fn the_quota_is_per_owner_and_exited_terminals_free_their_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let manager = PtyManager::default();
        let mut hostile = vec![];
        for _ in 0..OWNER_TERMINALS {
            hostile.push(spawn(&manager, "hostile", dir.path(), "sleep 60")?);
        }
        assert!(
            spawn(&manager, "hostile", dir.path(), "sleep 60").is_err(),
            "one owner cannot exceed its own quota"
        );
        // Another owner is not starved by the first one.
        let other = spawn(&manager, "other", dir.path(), "sleep 60")?;
        // A killed terminal leaves the table once its process is gone.
        manager.kill(&hostile[0], "hostile")?;
        assert!(eventually(|| entries(&manager) == OWNER_TERMINALS));
        let again = spawn(&manager, "hostile", dir.path(), "sleep 60")?;
        // A terminal that exits on its own stops counting at once and leaves
        // once its final output was read.
        let quick = spawn(&manager, "other", dir.path(), "printf done")?;
        assert!(eventually(|| {
            manager
                .terminals
                .lock()
                .unwrap()
                .get(&quick)
                .is_some_and(|t| !t.live() && t.drained.load(Ordering::Acquire))
        }));
        let last = manager.read(&quick, "other")?;
        assert_eq!(last["exited"], true);
        assert!(last["text"].as_str().unwrap().contains("done"));
        assert!(manager.read(&quick, "other").is_err());
        manager.close_owner("hostile");
        manager.close_owner("other");
        assert_eq!(entries(&manager), 0);
        let _ = (other, again);
        Ok(())
    }

    #[test]
    fn closing_a_workspace_stops_and_waits_for_its_terminals_only() -> Result<()> {
        let (inside, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let nested = inside.path().join("nested");
        std::fs::create_dir(&nested)?;
        let manager = PtyManager::default();
        let a = spawn(&manager, "one", inside.path(), "sleep 60")?;
        let b = spawn(&manager, "two", &nested, "sleep 60")?;
        let c = spawn(&manager, "three", outside.path(), "sleep 60")?;
        let handles: Vec<Arc<Terminal>> = {
            let terminals = manager.terminals.lock().unwrap();
            [&a, &b].iter().map(|id| terminals[*id].clone()).collect()
        };
        manager.close_workspace(inside.path())?;
        for terminal in &handles {
            assert!(
                terminal.child.lock().unwrap().try_wait()?.is_some(),
                "close_workspace returns only after the process exited"
            );
        }
        assert!(manager.read(&a, "one").is_err());
        assert!(manager.read(&b, "two").is_err());
        assert_eq!(manager.read(&c, "three")?["exited"], false);
        manager.close_owner("three");
        Ok(())
    }
}
