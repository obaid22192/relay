//! The terminal side: one thread that draws and reads keys, fed by the network tasks.

use std::io::{stdout, IsTerminal, Stdout};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEvent,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::layout::Rect;
use ratatui::Terminal;
use rly_core::{now_ms, DashboardSnapshot, Result, RlyError};
use rly_mcp::DaemonHttpClient;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::keys::{on_key, on_paste, Effect, Input, PasteDetector};
use super::model::{Connection, Message, Model};
use super::net::{
    drain, follow_events, keep_fetching, run_action, Daemon, Fetcher, OperatorApi, Update,
};
use super::view::{self, Theme};

/// How long the UI waits for a key before it looks at the network again.
const TICK: Duration = Duration::from_millis(50);
/// Ages on screen move on even when nothing happens.
const REDRAW_EVERY_MS: u64 = 1000;
const UPDATES_KEPT: usize = 1024;
/// Starts messages that the next successful refresh makes obsolete.
const REFRESH_FAILED: &str = "cannot refresh: ";

/// One frame as plain text, and the snapshot it was made from. No raw mode, no alternate screen.
pub async fn snapshot(
    repo_root: &Path,
    client: DaemonHttpClient,
    theme: Theme,
    width: u16,
    height: u16,
) -> Result<(String, DashboardSnapshot)> {
    let daemon = Daemon::new(repo_root.to_path_buf(), client);
    let fetched = Fetcher::default().fetch(&daemon).await?;
    let model = Model::new(fetched, Connection::OneShot, now_ms());
    let mut terminal = Terminal::new(TestBackend::new(width, height))
        .map_err(|e| RlyError::Runtime(format!("cannot render the dashboard: {e}")))?;
    terminal
        .draw(|frame| view::draw(&model, theme, frame))
        .map_err(|e| RlyError::Runtime(format!("cannot render the dashboard: {e}")))?;
    let text = view::buffer_text(terminal.backend().buffer());
    Ok((text, model.snapshot))
}

/// Run the dashboard until the operator quits. `attach` takes the terminal over for one agent.
pub async fn run(
    repo_root: PathBuf,
    client: DaemonHttpClient,
    theme: Theme,
    attach: impl Fn(&Handle, &str) -> Result<()> + Send + 'static,
) -> Result<()> {
    if !stdout().is_terminal() || !std::io::stdin().is_terminal() {
        return Err(RlyError::InvalidArgument(
            "`rly tui` needs a terminal; use `rly tui --snapshot` to print one frame".to_string(),
        ));
    }
    let daemon = Arc::new(Daemon::new(repo_root, client));
    let mut fetcher = Fetcher::default();
    // The first fetch happens before the screen changes, so its error is an ordinary one.
    let fetched = fetcher.fetch(daemon.as_ref()).await?;
    let model = Model::new(fetched, Connection::Connecting, now_ms());

    let wanted = Arc::new(Notify::new());
    let (updates_tx, updates_rx) = mpsc::channel(UPDATES_KEPT);
    let signals = Arc::new(Signals::default());
    let mut tasks = listen_for_signals(&signals);
    tasks.extend([
        tokio::spawn(keep_fetching(
            daemon.clone(),
            fetcher,
            wanted.clone(),
            updates_tx.clone(),
        )),
        tokio::spawn(follow_events(
            daemon.clone(),
            wanted.clone(),
            updates_tx.clone(),
        )),
    ]);

    let ui = Ui {
        model,
        theme,
        daemon,
        wanted,
        updates_tx,
        updates_rx,
        signals,
        paste: PasteDetector::default(),
        runtime: Handle::current(),
    };
    let result = tokio::task::spawn_blocking(move || ui.run(&attach)).await;
    for task in tasks {
        task.abort();
    }
    result.map_err(|e| RlyError::Runtime(format!("the dashboard crashed: {e}")))?
}

#[derive(Debug, Clone, Copy)]
enum Signal {
    /// Ctrl+C that did not arrive as a key. In raw mode it does, so this one was typed while an
    /// attached session had the terminal, or another program has turned raw mode off.
    Interrupt,
    /// SIGTERM, SIGHUP, Ctrl+Break, or the console window was closed.
    End,
}

/// What signals ask of the dashboard. Flags rather than messages: they cannot be stuck behind a
/// full queue, and one that arrives during an attach is still there afterwards.
///
/// An interrupt never ends the dashboard. One meant for an attached session can be recorded after
/// that session has returned, and nothing tells it from a later one.
#[derive(Default)]
struct Signals {
    interrupted: AtomicBool,
    ended: AtomicBool,
}

impl Signals {
    fn record(&self, signal: Signal) {
        let flag = match signal {
            Signal::Interrupt => &self.interrupted,
            Signal::End => &self.ended,
        };
        flag.store(true, Ordering::SeqCst);
    }

    fn must_end(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// Whether to take the terminal back and redraw; true once for the interrupts so far.
    fn take_interrupt(&self) -> bool {
        self.interrupted.swap(false, Ordering::SeqCst)
    }
}

/// Listening also keeps a Ctrl+C in an attached agent from ending the TUI around it.
fn listen_for_signals(signals: &Arc<Signals>) -> Vec<JoinHandle<()>> {
    let mut tasks = Vec::new();
    macro_rules! forward {
        ($listener:expr, $signal:expr) => {
            if let Ok(mut listener) = $listener {
                let signals = signals.clone();
                tasks.push(tokio::spawn(async move {
                    while listener.recv().await.is_some() {
                        signals.record($signal);
                    }
                }));
            }
        };
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        forward!(signal(SignalKind::interrupt()), Signal::Interrupt);
        forward!(signal(SignalKind::terminate()), Signal::End);
        forward!(signal(SignalKind::hangup()), Signal::End);
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};
        forward!(ctrl_c(), Signal::Interrupt);
        forward!(ctrl_break(), Signal::End);
        // Windows gives the process about five seconds after this one.
        forward!(ctrl_close(), Signal::End);
    }
    tasks
}

type Screen = Terminal<CrosstermBackend<Stdout>>;

struct Ui {
    model: Model,
    theme: Theme,
    daemon: Arc<Daemon>,
    wanted: Arc<Notify>,
    updates_tx: Sender<Update>,
    updates_rx: Receiver<Update>,
    signals: Arc<Signals>,
    paste: PasteDetector,
    runtime: Handle,
}

impl Ui {
    fn run(mut self, attach: &dyn Fn(&Handle, &str) -> Result<()>) -> Result<()> {
        let _guard = ScreenGuard::enter()?;
        let mut screen: Screen = Terminal::new(CrosstermBackend::new(stdout()))?;
        let mut drawn_at = 0;
        let mut dirty = true;
        loop {
            if PANICKED.load(Ordering::SeqCst) {
                // A network task panicked: the hook has already given the terminal back.
                return Err(RlyError::Runtime("the dashboard crashed".to_string()));
            }
            if self.signals.must_end() {
                return Ok(());
            }
            if self.signals.take_interrupt() {
                // With raw mode on again, the next Ctrl+C is a key and quits.
                let _ = disable_raw_mode();
                enable_raw_mode()?;
                redraw_all(&mut screen)?;
                dirty = true;
            }
            self.model.now_ms = now_ms();
            for update in drain(&mut self.updates_rx) {
                dirty = true;
                self.apply(update);
            }
            if dirty || self.model.now_ms.abs_diff(drawn_at) >= REDRAW_EVERY_MS {
                let size = screen.size()?;
                let area = Rect::new(0, 0, size.width, size.height);
                view::clamp_scroll(&mut self.model, self.theme, area);
                screen.draw(|frame| view::draw(&self.model, self.theme, frame))?;
                drawn_at = self.model.now_ms;
                dirty = false;
            }
            if !event::poll(TICK)? {
                continue;
            }
            dirty = true;
            for input in self.read_input()? {
                let effect = match input {
                    Input::Key(key) => on_key(&mut self.model, key),
                    Input::Paste(text) => {
                        on_paste(&mut self.model, &text);
                        None
                    }
                };
                match effect {
                    Some(Effect::Quit) => return Ok(()),
                    Some(Effect::Attach(agent_id)) => {
                        self.attach(&mut screen, &agent_id, attach)?;
                        break;
                    }
                    Some(effect) => self.start(effect),
                    None => {}
                }
            }
        }
    }

    /// All input that is waiting; there is some.
    fn read_input(&mut self) -> Result<Vec<Input>> {
        let mut inputs = Vec::new();
        let mut keys: Vec<KeyEvent> = Vec::new();
        loop {
            match event::read()? {
                Event::Key(key) => keys.push(key),
                Event::Paste(text) => inputs.push(Input::Paste(text)),
                _ => {}
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
        self.model.now_ms = now_ms();
        if cfg!(windows) {
            inputs.extend(self.paste.sort(keys, self.model.now_ms));
        } else {
            inputs.extend(keys.into_iter().map(Input::Key));
        }
        Ok(inputs)
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Event(event) => {
                if self.model.apply_event(*event) {
                    self.wanted.notify_one();
                }
            }
            Update::Fetched(fetched) => {
                self.model.apply_fetched(*fetched);
                let message = &mut self.model.message;
                if message
                    .as_ref()
                    .is_some_and(|m| m.text.starts_with(REFRESH_FAILED))
                {
                    *message = None;
                }
            }
            Update::FetchFailed(text) => {
                // Without a connection the status bar says it already.
                if self.model.connection == Connection::Live {
                    self.say(format!("{REFRESH_FAILED}{text}"), true);
                }
            }
            Update::FullState(node) => self.model.full_state = Some(*node),
            Update::Connected { since_ms } => self.model.connected(since_ms),
            Update::Connection(connection) => self.model.connection = connection,
            Update::ActionDone { action, result } => {
                self.model.in_flight.retain(|running| *running != action);
                match result {
                    Ok(text) => self.say(text, false),
                    Err(text) => self.say(text, true),
                }
                self.wanted.notify_one();
            }
        }
    }

    fn say(&mut self, text: String, is_error: bool) {
        self.model.message = Some(Message { text, is_error });
    }

    /// Start a request in the background; its answer comes back as an `Update`.
    fn start(&self, effect: Effect) {
        let (daemon, updates) = (self.daemon.clone(), self.updates_tx.clone());
        match effect {
            Effect::Refetch => self.wanted.notify_one(),
            Effect::FetchState(id) => {
                self.runtime.spawn(async move {
                    let update = match daemon.state(&id).await {
                        Ok(node) => Update::FullState(Box::new(node)),
                        Err(err) => Update::FetchFailed(err.to_string()),
                    };
                    let _ = updates.send(update).await;
                });
            }
            Effect::Run(action) => {
                self.runtime.spawn(async move {
                    let result = run_action(daemon.as_ref(), &action).await;
                    let result = result.map_err(|err| err.to_string());
                    let _ = updates.send(Update::ActionDone { action, result }).await;
                });
            }
            Effect::Quit | Effect::Attach(_) => {}
        }
    }

    fn attach(
        &mut self,
        screen: &mut Screen,
        agent_id: &str,
        attach: &dyn Fn(&Handle, &str) -> Result<()>,
    ) -> Result<()> {
        leave_screen();
        println!("Attaching to {agent_id}; the dashboard returns when the session ends.");
        let result = attach(&self.runtime, agent_id);
        if self.signals.must_end() {
            return Ok(());
        }
        // Only saves a second redraw: a Ctrl+C recorded later than this is as harmless.
        self.signals.take_interrupt();
        enter_screen()?;
        redraw_all(screen)?;
        // Keys typed for the session are not for the dashboard.
        while event::poll(Duration::ZERO)? {
            event::read()?;
        }
        match result {
            Ok(()) => self.say(format!("The session with {agent_id} ended"), false),
            Err(err) => self.say(err.to_string(), true),
        }
        self.wanted.notify_one();
        Ok(())
    }
}

/// Make the next frame a complete one. Unlike `Terminal::clear` this does not ask the terminal
/// where the cursor is, which fails if it does not answer.
fn redraw_all(screen: &mut Screen) -> Result<()> {
    let size = screen.size()?;
    screen.resize(Rect::new(0, 0, size.width, size.height))?;
    Ok(())
}

static PANICKED: AtomicBool = AtomicBool::new(false);

/// Gives the terminal back on every way out: return, error and panic.
struct ScreenGuard;

impl ScreenGuard {
    fn enter() -> Result<Self> {
        static HOOK: Once = Once::new();
        HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                // Before the message is printed, or it is lost with the alternate screen.
                leave_screen();
                PANICKED.store(true, Ordering::SeqCst);
                previous(info);
            }));
        });
        let guard = Self;
        enter_screen()?;
        Ok(guard)
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        leave_screen();
    }
}

fn enter_screen() -> Result<()> {
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen)?;
    if !cfg!(windows) {
        // crossterm does not read these pastes on Windows; `PasteDetector` stands in there.
        let _ = execute!(stdout(), EnableBracketedPaste);
    }
    Ok(())
}

fn leave_screen() {
    // Each step is tried even if another one fails; there is nothing better to do with an error.
    if !cfg!(windows) {
        let _ = execute!(stdout(), DisableBracketedPaste);
    }
    let _ = execute!(stdout(), LeaveAlternateScreen, Show);
    let _ = disable_raw_mode();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupt_only_redraws_however_late_it_is_recorded() {
        let signals = Signals::default();
        assert!(!signals.take_interrupt());

        // A Ctrl+C typed to a session: seen when the attach returns, or only after that.
        signals.record(Signal::Interrupt);
        assert!(signals.take_interrupt());
        signals.record(Signal::Interrupt);
        assert!(!signals.must_end());
        assert!(signals.take_interrupt());
        assert!(!signals.take_interrupt(), "one redraw is enough");
    }

    #[test]
    fn an_end_signal_outlasts_an_attach_and_its_interrupts() {
        let signals = Signals::default();
        signals.record(Signal::End);
        signals.record(Signal::Interrupt);
        signals.take_interrupt();
        assert!(signals.must_end());
        assert!(signals.must_end(), "looking does not clear it");
    }
}
