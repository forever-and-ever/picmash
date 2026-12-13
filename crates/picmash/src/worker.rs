use crate::remote::LockSummary;
use anyhow::{Context as _, Result, anyhow, bail};
use atomic_write_file::AtomicWriteFile;
use crossbeam_channel::{Receiver, Sender, TrySendError, after, bounded, never, select};
use eternalist_apps::NativeWake;
use image::{RgbaImage, imageops};
use picmash_contract::{Side, Turn};
use picmash_engine::{
    AssetId, AssetView, CollectionId, CommandId, ComparisonPrompt, Engine, PreferenceEvaluation,
    PresentedAsset, Provenance, ScanProgress, SessionId, canonical_image,
};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    application_paths::{ApplicationPaths, PicmashPaths as _},
    armory::{Armory, Billet},
    configuration::{ImportPolicy, Probability, RemoteConfig},
    facets::source_label,
    remote::{
        ArchiveEffect, ArchiveLane, DuelVictor, Effect as RemoteEffect, Prepared, PromotionIntent,
        PromotionJudgment, Reactor, Summary as RemoteSummary,
    },
};

const COMMAND_CAPACITY: usize = 32;
const EVENT_CAPACITY: usize = 64;
pub const PROMPT_EDGE: u32 = 1_800;
const THUMB_EDGE: u32 = 360;
const CONTEXT_REVISION: &str = "poolrooms-pairwise-v1";

#[derive(Clone, Debug)]
pub struct Card {
    pub presentation: PresentedAsset,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub occurrence_count: u32,
    pub favorite: bool,
    pub duel_count: u32,
    pub preference_score: Option<f64>,
    pub provenance: Vec<Provenance>,
}

impl From<AssetView> for Card {
    fn from(view: AssetView) -> Self {
        Self {
            presentation: PresentedAsset {
                asset_id: view.id,
                occurrence_id: view.occurrence.id,
                render: view.occurrence.render,
                rotation_quarters: view.occurrence.rotation_quarters,
            },
            path: view.occurrence.path,
            width: view.occurrence.width,
            height: view.occurrence.height,
            occurrence_count: view.occurrence_count,
            favorite: view.favorite,
            duel_count: view.duel_count,
            preference_score: view.preference_score,
            provenance: view.provenance,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Blade {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Pair {
    pub left: PairCard,
    pub right: PairCard,
    pub left_blade: Blade,
    pub right_blade: Blade,
}

#[derive(Clone, Debug)]
pub enum PairCard {
    Local(Card),
    Remote(RemoteCard),
}

impl PairCard {
    pub const fn width(&self) -> u32 {
        match self {
            Self::Local(card) if card.presentation.rotation_quarters % 2 == 0 => card.width,
            Self::Local(card) => card.height,
            Self::Remote(card) => card.width,
        }
    }

    pub const fn height(&self) -> u32 {
        match self {
            Self::Local(card) if card.presentation.rotation_quarters % 2 == 0 => card.height,
            Self::Local(card) => card.width,
            Self::Remote(card) => card.height,
        }
    }

    #[cfg(feature = "egui-test")]
    pub const fn rotation_quarters(&self) -> u8 {
        match self {
            Self::Local(card) => card.presentation.rotation_quarters,
            Self::Remote(card) => card.rotation_quarters,
        }
    }

    pub const fn favorite(&self) -> bool {
        match self {
            Self::Local(card) => card.favorite,
            Self::Remote(_) => false,
        }
    }

    pub const fn duel_count(&self) -> Option<u32> {
        match self {
            Self::Local(card) => Some(card.duel_count),
            Self::Remote(_) => None,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Local(card) => &card.path,
            Self::Remote(card) => &card.path,
        }
    }

    pub const fn remote(&self) -> Option<&RemoteCard> {
        match self {
            Self::Local(_) => None,
            Self::Remote(card) => Some(card),
        }
    }

    pub(crate) fn local_mut(&mut self) -> Option<&mut Card> {
        match self {
            Self::Local(card) => Some(card),
            Self::Remote(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RemoteCard {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    #[cfg(feature = "egui-test")]
    pub rotation_quarters: u8,
    pub title: String,
    pub source: String,
    pub stream: String,
}

#[derive(Clone, Debug)]
pub struct Summary {
    pub root: PathBuf,
    pub visible_assets: usize,
    pub scan_failures: usize,
    pub evaluation: Option<PreferenceEvaluation>,
}

/// Identifies one rendering, not the assets or even the duel. Rotating
/// a challenger and returning to its original orientation is a new presentation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PresentationId(u64);

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Choose(Side),
    Favorite(Side),
    Hide(Side),
    RejectRemote,
    RejectStream,
    LockStream,
    Rotate(Side, Turn),
}

#[derive(Debug)]
pub enum Command {
    Load(PathBuf),
    Rescan,
    On(PresentationId, Action),
    FavoriteAsset(AssetId),
    UnlockStream(LockSummary),
    ConfigureRemote(RemoteConfig),
    Thumbnail { asset_id: AssetId, bucket: u8 },
    Full { asset_id: AssetId, bound: [u32; 2] },
}

#[derive(Debug)]
pub enum Event {
    NeedCollection,
    Busy(&'static str),
    ScanStarted(PathBuf),
    ScanProgress(ScanProgress),
    Catalog {
        summary: Summary,
        cards: Vec<Card>,
    },
    CatalogRefreshed {
        summary: Summary,
        cards: Vec<Card>,
    },
    Pair(PresentationId, Box<Pair>),
    LockSettled(RemoteSummary),
    Remote(RemoteSummary),
    RemoteFault(String),
    ArchiveFault(String),
    NoComparison,
    /// The chamber waits for the locked stream's next challenger.
    Awaiting,
    /// A focused harvest found the locked stream, titled here, exhausted
    /// and released it.
    Exhausted(String),
    Favorite {
        asset_id: AssetId,
        active: bool,
    },
    Thumbnail {
        asset_id: AssetId,
        bucket: u8,
        blade: Blade,
    },
    ThumbnailFault {
        asset_id: AssetId,
        bucket: u8,
        message: String,
    },
    Full {
        asset_id: AssetId,
        source: Blade,
        display: Option<Blade>,
    },
    FullFault {
        asset_id: AssetId,
        message: String,
    },
    Fault(String),
}

pub struct Worker {
    commands: Sender<Command>,
    pub events: Receiver<Event>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[test]
fn queued_actions_never_inherit_a_successor() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let paths = ApplicationPaths {
        config: dir.join("config"),
        data: dir.join("data"),
        local_data: dir.join("db"),
        cache: dir.join("cache"),
        state: dir.join("state"),
        runtime: None,
    };
    paths.prepare()?;
    let set = dir.join("set");
    fs::create_dir(&set)?;
    // Only two assets: a successor can show the very same images. Even
    // an identical arrangement of slots must not inherit a queued vote.
    for (name, colour) in [("red", [255, 0, 0]), ("blue", [0, 0, 255])] {
        image::RgbImage::from_pixel(64, 64, image::Rgb(colour))
            .save(set.join(format!("{name}.png")))?;
    }
    let worker = Worker::spawn(
        &egui::Context::default(),
        paths,
        Some(set),
        RemoteConfig::default(),
    )?;
    let read = || {
        worker
            .events
            .recv_timeout(std::time::Duration::from_secs(15))
    };
    let (mut id, mut pair) = loop {
        match read()? {
            Event::Pair(id, pair) => break (id, pair),
            Event::Fault(reason) => bail!("{reason}"),
            _ => {}
        }
    };
    for expected in 1..=2 {
        let PairCard::Local(left) = &pair.left else {
            bail!("expected a local pair")
        };
        for action in [
            Action::Choose(Side::Right),
            Action::Choose(Side::Left),
            Action::Hide(Side::Right),
        ] {
            worker.send(Command::On(id, action))?;
        }
        // A read on the command queue fences all preceding writes.
        worker.send(Command::Full {
            asset_id: left.presentation.asset_id.clone(),
            bound: [64; 2],
        })?;
        let mut successor = None;
        let mut counts = Vec::new();
        loop {
            match read()? {
                Event::Pair(ticket, next) => assert!(successor.replace((ticket, next)).is_none()),
                Event::CatalogRefreshed { cards, .. } => {
                    counts = cards.iter().map(|c| c.duel_count).collect();
                }
                Event::Full { .. } => break,
                Event::Fault(reason)
                | Event::FullFault {
                    message: reason, ..
                } => bail!("{reason}"),
                _ => {}
            }
        }
        assert_eq!(counts, [expected, expected]);
        (id, pair) = successor.context("no successor")?;
    }
    Ok(())
}

impl Worker {
    pub fn spawn(
        ctx: &egui::Context,
        paths: ApplicationPaths,
        initial: Option<PathBuf>,
        remote: RemoteConfig,
    ) -> Result<Self> {
        let (commands, command_rx) = bounded(COMMAND_CAPACITY);
        let (event_tx, events) = bounded(EVENT_CAPACITY);
        let wake = NativeWake::from_context(ctx);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("picmash-engine".to_owned())
            .spawn(move || {
                run(
                    command_rx,
                    event_tx,
                    wake,
                    paths,
                    initial,
                    remote,
                    worker_stop,
                );
            })
            .context("spawn Picmash engine worker")?;
        Ok(Self {
            commands,
            events,
            stop,
            thread: Some(thread),
        })
    }

    pub fn send(&self, command: Command) -> Result<()> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                TrySendError::Full(_) => anyhow!("Picmash is still tending its previous commands"),
                TrySendError::Disconnected(_) => anyhow!("Picmash's engine worker has stopped"),
            })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let (grave, _receiver) = bounded(0);
        let commands = std::mem::replace(&mut self.commands, grave);
        drop(commands);
        let (_sender, grave) = bounded(0);
        let events = std::mem::replace(&mut self.events, grave);
        drop(events);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("Picmash engine worker panicked during retirement");
        }
    }
}

struct ActiveCollection {
    engine: Engine,
    id: CollectionId,
    session: SessionId,
    root: PathBuf,
    scan_failures: usize,
}

impl ActiveCollection {
    fn catalog(&self) -> Result<(Summary, Vec<Card>)> {
        let snapshot = self.engine.rebuild_preferences(self.id)?;
        let cards: Vec<_> = self
            .engine
            .assets(self.id)?
            .into_iter()
            .map(Card::from)
            .collect();
        let summary = Summary {
            root: self.root.clone(),
            visible_assets: cards.len(),
            scan_failures: self.scan_failures,
            evaluation: snapshot.evaluation,
        };
        Ok((summary, cards))
    }
}

impl Drop for ActiveCollection {
    fn drop(&mut self) {
        if let Err(error) = self.engine.end_session(&self.session) {
            eprintln!("could not retire Picmash judgment session: {error}");
        }
    }
}

impl EngineState {
    fn active(&self) -> Result<&ActiveCollection> {
        self.active.as_ref().context("no collection is active")
    }
}

struct EngineState {
    engine: Engine,
    paths: ApplicationPaths,
    stop: Arc<AtomicBool>,
    active: Option<ActiveCollection>,
    presentation: PresentationId,
    prompt: Option<LivePrompt>,
    cards: Vec<Card>,
    remote: Reactor,
    archive: ArchiveLane,
    armory: Armory,
    remote_probability: Probability,
    lottery: Lottery,
    remote_anchor_cursor: usize,
}

enum LivePrompt {
    Local {
        prompt: ComparisonPrompt,
        born: Instant,
    },
    Remote {
        candidate: Box<Prepared>,
        anchor: PresentedAsset,
        rotation_quarters: u8,
        born: Instant,
        duel_command: CommandId,
        duel_response_ms: Option<u32>,
        favorite_command: CommandId,
    },
}

/// A xorshift stream that knows its next sample before drawing it, so the
/// blades a draw will choose can be forged ahead of it.
struct Lottery {
    state: u64,
    next: u16,
}

impl Lottery {
    fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        let mut lottery = Self {
            state: seed ^ 0x9e37_79b9_7f4a_7c15,
            next: 0,
        };
        lottery.next = lottery.advance();
        lottery
    }

    fn advance(&mut self) -> u16 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        (self.state % 1_000) as u16
    }

    const fn peek(&self) -> u16 {
        self.next
    }

    fn draw(&mut self) -> u16 {
        let drawn = self.next;
        self.next = self.advance();
        drawn
    }
}

fn run(
    commands: Receiver<Command>,
    events: Sender<Event>,
    wake: NativeWake,
    paths: ApplicationPaths,
    initial: Option<PathBuf>,
    remote_config: RemoteConfig,
    stop: Arc<AtomicBool>,
) {
    let result = Engine::open(paths.database_path())
        .map_err(anyhow::Error::from)
        .and_then(|engine| {
            let mut remote = Reactor::open(&paths, &remote_config)?;
            remote.reconcile_provenance(&engine)?;
            let archive = ArchiveLane::raise()?;
            for intent in remote.take_restored_promotions() {
                reserve_promotion(&engine, &intent)?;
                archive.submit(intent)?;
            }
            Ok(EngineState {
                engine,
                paths,
                stop: Arc::clone(&stop),
                active: None,
                presentation: PresentationId(0),
                prompt: None,
                cards: Vec::new(),
                remote,
                archive,
                armory: Armory::raise()?,
                remote_probability: remote_config.sample_probability,
                lottery: Lottery::new(),
                remote_anchor_cursor: 0,
            })
        });
    let mut state = match result {
        Ok(state) => state,
        Err(error) => {
            publish(&events, &wake, Event::Fault(format!("{error:#}")));
            return;
        }
    };
    let restored = match initial {
        Some(root) => Ok(Some(root)),
        None => restore_collection(&state.paths.active_collection_path()),
    };
    match restored {
        Ok(Some(root)) => conduct(&mut state, &events, &wake, Command::Load(root)),
        Ok(None) => publish(&events, &wake, Event::NeedCollection),
        Err(error) => publish(&events, &wake, Event::Fault(format!("{error:#}"))),
    }
    let remote_completions = state.remote.completions().clone();
    let archive_completions = state.archive.completions().clone();
    let mut forged = state.armory.forged().clone();
    while !stop.load(Ordering::Acquire) {
        let deadline = after(state.remote.wait());
        select! {
            recv(commands) -> command => match command {
                Ok(command) => conduct(&mut state, &events, &wake, command),
                Err(_) => break,
            },
            recv(remote_completions) -> completion => match completion {
                Ok(completion) => {
                    service_remote(&mut state, &events, &wake, Some(completion));
                    provision(&mut state);
                }
                Err(_) => break,
            },
            recv(archive_completions) -> completion => match completion {
                Ok(completion) => {
                    service_archive(&mut state, &events, &wake, completion);
                    provision(&mut state);
                }
                Err(_) => break,
            },
            recv(forged) -> blade => match blade {
                Ok(blade) => state.armory.receive(blade),
                Err(_) => forged = never(),
            },
            recv(deadline) -> _ => service_remote(&mut state, &events, &wake, None),
        }
    }
}

fn conduct(state: &mut EngineState, events: &Sender<Event>, wake: &NativeWake, command: Command) {
    let result = match command {
        Command::Load(root) => load_collection(state, events, wake, &root),
        Command::Rescan => rescan(state, events, wake),
        Command::On(id, action) => {
            if id != state.presentation {
                if matches!(action, Action::LockStream) {
                    publish(events, wake, Event::LockSettled(state.remote.summary()));
                }
                return;
            }
            match action {
                Action::Choose(side) => choose(state, events, wake, side),
                Action::Favorite(side) => favorite(state, events, wake, side),
                Action::Hide(side) => hide(state, events, wake, side),
                Action::RejectRemote => reject_remote(state, events, wake),
                Action::RejectStream => reject_stream(state, events, wake),
                Action::LockStream => lock_stream(state, events, wake),
                Action::Rotate(side, turn) => rotate(state, events, wake, side, turn),
            }
        }
        Command::FavoriteAsset(asset_id) => favorite_asset(state, events, wake, &asset_id),
        Command::UnlockStream(lock) => unlock_stream(state, events, wake, &lock),
        Command::ConfigureRemote(config) => configure_remote(state, events, wake, &config),
        Command::Thumbnail { asset_id, bucket } => {
            let result = thumbnail(state, events, wake, &asset_id, bucket);
            if let Err(error) = result {
                publish(
                    events,
                    wake,
                    Event::ThumbnailFault {
                        asset_id,
                        bucket,
                        message: format!("{error:#}"),
                    },
                );
            }
            return;
        }
        Command::Full { asset_id, bound } => {
            let result = full(state, events, wake, &asset_id, bound);
            if let Err(error) = result {
                publish(
                    events,
                    wake,
                    Event::FullFault {
                        asset_id,
                        message: format!("{error:#}"),
                    },
                );
            }
            return;
        }
    };
    if let Err(error) = result {
        publish(events, wake, Event::Fault(format!("{error:#}")));
    }
    provision(state);
}

fn load_collection(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    root: &Path,
) -> Result<()> {
    publish(events, wake, Event::ScanStarted(root.to_path_buf()));
    let stop = Arc::clone(&state.stop);
    let Some(scan) = state.engine.scan_with_control(
        root,
        || stop.load(Ordering::Acquire),
        |progress| publish(events, wake, Event::ScanProgress(progress)),
    )?
    else {
        return Ok(());
    };
    // Keep the displayed pair's session live until its successor has a
    // catalog and a durable pointer to the exact root the engine scanned.
    let next = ActiveCollection {
        engine: state.engine.clone(),
        id: scan.collection_id,
        root: state.engine.collection(scan.collection_id)?.root,
        scan_failures: scan.failures.len(),
        session: state
            .engine
            .start_session(scan.collection_id, CONTEXT_REVISION)?
            .id,
    };
    let (summary, cards) = next.catalog()?;
    state.remote.activate()?;
    persist_collection(&state.paths.active_collection_path(), &next.root)?;
    state.active = Some(next);
    state.prompt = None;
    state.armory.order([]);
    publish(events, wake, Event::Remote(state.remote.summary()));
    install_catalog(state, events, wake, summary, cards)
}

fn rescan(state: &mut EngineState, events: &Sender<Event>, wake: &NativeWake) -> Result<()> {
    let root = state.active()?.root.clone();
    load_collection(state, events, wake, &root)
}

fn choose(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    side: Side,
) -> Result<()> {
    if let Some(LivePrompt::Remote {
        born,
        duel_response_ms,
        ..
    }) = state.prompt.as_mut()
        && duel_response_ms.is_none()
    {
        *duel_response_ms = Some(elapsed_ms(*born));
    }
    let prompt = state
        .prompt
        .as_ref()
        .context("there is no live comparison to judge")?;
    match prompt {
        LivePrompt::Local { prompt, born } => {
            let prompt = prompt.clone();
            let response_ms = elapsed_ms(*born);
            let winner = match side {
                Side::Left => &prompt.left.asset_id,
                Side::Right => &prompt.right.asset_id,
            };
            state.engine.record_comparison(
                &prompt.id,
                winner,
                &CommandId::fresh(),
                Some(response_ms),
            )?;
            state.prompt = None;
            forge_pair(state, events, wake)?;
            let collection = state.active()?.id;
            refresh_collection(state, events, wake, collection)
        }
        LivePrompt::Remote {
            candidate,
            anchor,
            rotation_quarters,
            born,
            duel_command,
            duel_response_ms,
            ..
        } => {
            let candidate = candidate.clone();
            let anchor = anchor.clone();
            let rotation_quarters = *rotation_quarters;
            let duel_command = duel_command.clone();
            let response_ms = duel_response_ms.unwrap_or_else(|| elapsed_ms(*born));
            let remote_won = side == Side::Right;
            if remote_won || candidate.discovery.import_policy == ImportPolicy::NotX {
                let session_id = state.active()?.session.clone();
                queue_promotion(
                    state,
                    &candidate,
                    rotation_quarters,
                    PromotionJudgment::Duel {
                        session_id,
                        anchor,
                        victor: if remote_won {
                            DuelVictor::Challenger
                        } else {
                            DuelVictor::Anchor
                        },
                        command_id: duel_command,
                        response_ms,
                    },
                )?;
                publish(events, wake, Event::Remote(state.remote.summary()));
            } else {
                state.remote.note_duel(&candidate, false)?;
                state.remote.reject_offer()?;
            }
            state.prompt = None;
            forge_pair(state, events, wake)
        }
    }
}

fn favorite(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    side: Side,
) -> Result<()> {
    match state
        .prompt
        .as_ref()
        .context("there is no live comparison")?
    {
        LivePrompt::Local { prompt, .. } => {
            let asset_id = match side {
                Side::Left => prompt.left.asset_id.clone(),
                Side::Right => prompt.right.asset_id.clone(),
            };
            favorite_asset(state, events, wake, &asset_id)
        }
        LivePrompt::Remote {
            candidate,
            anchor,
            rotation_quarters,
            favorite_command,
            ..
        } => match side {
            Side::Left => {
                let anchor = anchor.clone();
                favorite_asset(state, events, wake, &anchor.asset_id)
            }
            Side::Right => {
                let candidate = candidate.clone();
                let rotation_quarters = *rotation_quarters;
                let favorite_command = favorite_command.clone();
                let session_id = state.active()?.session.clone();
                queue_promotion(
                    state,
                    &candidate,
                    rotation_quarters,
                    PromotionJudgment::Favorite {
                        session_id,
                        command_id: favorite_command,
                    },
                )?;
                state.prompt = None;
                publish(events, wake, Event::Remote(state.remote.summary()));
                forge_pair(state, events, wake)
            }
        },
    }
}

fn favorite_asset(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    asset_id: &AssetId,
) -> Result<()> {
    let slot = state
        .cards
        .iter()
        .position(|card| &card.presentation.asset_id == asset_id)
        .context("comparison asset left the active catalog")?;
    let active = !state.cards[slot].favorite;
    state.engine.set_favorite(
        &state.active()?.session,
        asset_id,
        active,
        &CommandId::fresh(),
    )?;
    state.cards[slot].favorite = active;
    publish(
        events,
        wake,
        Event::Favorite {
            asset_id: asset_id.clone(),
            active,
        },
    );
    Ok(())
}

fn hide(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    side: Side,
) -> Result<()> {
    let LivePrompt::Local { prompt, .. } = state
        .prompt
        .as_ref()
        .context("there is no live comparison")?
    else {
        bail!("a remote challenger must be rejected, not hidden");
    };
    let asset = match side {
        Side::Left => prompt.left.asset_id.clone(),
        Side::Right => prompt.right.asset_id.clone(),
    };
    publish(events, wake, Event::Busy("WITHDRAWING IMAGE"));
    state.engine.set_hidden(state.active()?.id, &asset, true)?;
    state.prompt = None;
    publish_collection(state, events, wake)
}

fn reject_remote(state: &mut EngineState, events: &Sender<Event>, wake: &NativeWake) -> Result<()> {
    ensure_remote_prompt(state)?;
    state.remote.reject_offer()?;
    state.prompt = None;
    forge_pair(state, events, wake)
}

fn rotate(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    side: Side,
    turn: Turn,
) -> Result<()> {
    if side == Side::Right
        && let Some(LivePrompt::Remote {
            candidate,
            anchor,
            rotation_quarters,
            ..
        }) = state.prompt.as_mut()
    {
        let quarters = match turn {
            Turn::Clockwise => (*rotation_quarters + 1) % 4,
            Turn::Counterclockwise => (*rotation_quarters + 3) % 4,
        };
        let pair = remote_pair(&state.cards, &mut state.armory, candidate, anchor, quarters)?;
        *rotation_quarters = quarters;
        present(state, events, wake, pair);
        return Ok(());
    }
    let occurrence = match state
        .prompt
        .as_ref()
        .context("there is no live comparison")?
    {
        LivePrompt::Local { prompt, .. } => match side {
            Side::Left => prompt.left.occurrence_id,
            Side::Right => prompt.right.occurrence_id,
        },
        LivePrompt::Remote { anchor, .. } => anchor.occurrence_id,
    };
    publish(events, wake, Event::Busy("TURNING IMAGE"));
    let _rotation = state.engine.rotate_occurrence(
        occurrence,
        match turn {
            Turn::Clockwise => 1,
            Turn::Counterclockwise => -1,
        },
    )?;
    state.prompt = None;
    publish_collection(state, events, wake)
}

fn thumbnail(
    state: &EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    asset_id: &AssetId,
    bucket: u8,
) -> Result<()> {
    let card = state
        .cards
        .iter()
        .find(|card| &card.presentation.asset_id == asset_id)
        .context("thumbnail asset left the active catalog")?;
    let blade = decode_thumbnail(
        &card.path,
        card.presentation.rotation_quarters,
        THUMB_EDGE.saturating_mul(1_u32 << bucket.min(2)),
    )?;
    publish(
        events,
        wake,
        Event::Thumbnail {
            asset_id: asset_id.clone(),
            bucket,
            blade,
        },
    );
    Ok(())
}

fn full(
    state: &EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    asset_id: &AssetId,
    bound: [u32; 2],
) -> Result<()> {
    let card = state
        .cards
        .iter()
        .find(|card| &card.presentation.asset_id == asset_id)
        .context("viewer asset left the active catalog")?;
    let image = decode_rgba(&card.path, card.presentation.rotation_quarters)?;
    let display = (image.width() > bound[0] || image.height() > bound[1])
        .then(|| blade(fitted_thumbnail(&image, bound[0], bound[1])));
    publish(
        events,
        wake,
        Event::Full {
            asset_id: asset_id.clone(),
            source: blade(image),
            display,
        },
    );
    Ok(())
}

fn publish_collection(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
) -> Result<()> {
    let (summary, cards) = state.active()?.catalog()?;
    install_catalog(state, events, wake, summary, cards)
}

fn install_catalog(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    summary: Summary,
    cards: Vec<Card>,
) -> Result<()> {
    state.cards.clone_from(&cards);
    publish(events, wake, Event::Catalog { summary, cards });
    forge_pair(state, events, wake)
}

fn refresh_collection(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    collection: CollectionId,
) -> Result<()> {
    let Some(active) = state
        .active
        .as_ref()
        .filter(|active| active.id == collection)
    else {
        return Ok(());
    };
    let (summary, cards) = active.catalog()?;
    state.cards.clone_from(&cards);
    publish(events, wake, Event::CatalogRefreshed { summary, cards });
    if state.prompt.is_none() {
        forge_pair(state, events, wake)?;
    }
    Ok(())
}

fn forge_pair(state: &mut EngineState, events: &Sender<Event>, wake: &NativeWake) -> Result<()> {
    let locked = state.remote.locked();
    if !state.cards.is_empty()
        && (locked || state.cards.len() < 2 || state.remote_probability.draw(state.lottery.draw()))
        && let Some(candidate) = state.remote.offer()?
    {
        let slot = state.remote_anchor_cursor % state.cards.len();
        state.remote_anchor_cursor = state.remote_anchor_cursor.wrapping_add(1);
        let anchor = state.cards[slot].presentation.clone();
        let pair = remote_pair(&state.cards, &mut state.armory, &candidate, &anchor, 0)?;
        state.prompt = Some(LivePrompt::Remote {
            candidate: Box::new(candidate),
            anchor,
            rotation_quarters: 0,
            born: Instant::now(),
            duel_command: CommandId::fresh(),
            duel_response_ms: None,
            favorite_command: CommandId::fresh(),
        });
        present(state, events, wake, pair);
        publish(events, wake, Event::Remote(state.remote.summary()));
        return Ok(());
    }
    if locked && !state.cards.is_empty() {
        state.prompt = None;
        publish(events, wake, Event::Awaiting);
        return Ok(());
    }
    if state.cards.len() < 2 {
        state.prompt = None;
        publish(events, wake, Event::NoComparison);
        return Ok(());
    }
    let prompt = state.engine.propose_comparison(&state.active()?.session)?;
    let left = card_for(&state.cards, &prompt.left.asset_id)?.clone();
    let right = card_for(&state.cards, &prompt.right.asset_id)?.clone();
    let left_blade = state.armory.draw(&billet(&left))?;
    let right_blade = state.armory.draw(&billet(&right))?;
    state.prompt = Some(LivePrompt::Local {
        prompt,
        born: Instant::now(),
    });
    present(
        state,
        events,
        wake,
        Pair {
            left: PairCard::Local(left),
            right: PairCard::Local(right),
            left_blade,
            right_blade,
        },
    );
    Ok(())
}

fn present(state: &mut EngineState, events: &Sender<Event>, wake: &NativeWake, pair: Pair) {
    state.presentation.0 = state.presentation.0.wrapping_add(1);
    publish(
        events,
        wake,
        Event::Pair(state.presentation, Box::new(pair)),
    );
}

/// Orders from the armory the blades the next pair will show: the next offer
/// and its anchor when a lock holds or the next draw falls to a remote
/// challenger, else the pair the engine forecasts once the live prompt is
/// judged.
fn provision(state: &mut EngineState) {
    let resolving = matches!(state.prompt, Some(LivePrompt::Remote { .. }));
    let locked = state.remote.locked();
    let mut billets = Vec::new();
    if !state.cards.is_empty()
        && (locked || state.cards.len() < 2 || state.remote_probability.draw(state.lottery.peek()))
        && let Some(candidate) = state.remote.next_offer(resolving)
    {
        billets.push(billet(
            &state.cards[state.remote_anchor_cursor % state.cards.len()],
        ));
        billets.push(Billet {
            path: candidate.cache_path.clone(),
            rotation_quarters: 0,
        });
    } else if !locked
        && state.cards.len() >= 2
        && let Some(active) = &state.active
    {
        let pending = if let Some(LivePrompt::Local { prompt, .. }) = &state.prompt {
            Some([&prompt.left.asset_id, &prompt.right.asset_id])
        } else {
            None
        };
        if let Ok(Some(pair)) = state.engine.forecast_comparison(&active.session, pending) {
            billets.extend(
                pair.iter()
                    .filter_map(|asset| card_for(&state.cards, asset).ok())
                    .map(billet),
            );
        }
    }
    state.armory.order(billets);
}

fn billet(card: &Card) -> Billet {
    Billet {
        path: card.path.clone(),
        rotation_quarters: card.presentation.rotation_quarters,
    }
}

fn remote_pair(
    cards: &[Card],
    armory: &mut Armory,
    candidate: &Prepared,
    anchor: &PresentedAsset,
    rotation_quarters: u8,
) -> Result<Pair> {
    let left = card_for(cards, &anchor.asset_id)?.clone();
    let left_blade = armory.draw(&billet(&left))?;
    let right_blade = armory.draw(&Billet {
        path: candidate.cache_path.clone(),
        rotation_quarters,
    })?;
    let (width, height) = if rotation_quarters.is_multiple_of(2) {
        (candidate.discovery.width, candidate.discovery.height)
    } else {
        (candidate.discovery.height, candidate.discovery.width)
    };
    Ok(Pair {
        left: PairCard::Local(left),
        right: PairCard::Remote(RemoteCard {
            path: candidate.cache_path.clone(),
            width,
            height,
            #[cfg(feature = "egui-test")]
            rotation_quarters,
            title: candidate.discovery.title.clone(),
            source: source_label(&candidate.discovery.upstream),
            stream: candidate.discovery.stream_title.clone(),
        }),
        left_blade,
        right_blade,
    })
}

fn queue_promotion(
    state: &mut EngineState,
    candidate: &Prepared,
    rotation_quarters: u8,
    judgment: PromotionJudgment,
) -> Result<()> {
    let root = state.active()?.root.clone();
    let intent = state
        .remote
        .begin_promotion(candidate, root, rotation_quarters, judgment)?;
    if let Err(error) = reserve_promotion(&state.engine, &intent) {
        state.remote.abort_promotion(&intent)?;
        return Err(error);
    }
    if let Err(error) = state.archive.submit(intent.clone()) {
        state.remote.abort_promotion(&intent)?;
        state
            .engine
            .cancel_promoted_reservation(intent.judgment.command_id())?;
        return Err(error);
    }
    state.remote.drive()
}

fn reserve_promotion(engine: &Engine, intent: &PromotionIntent) -> Result<()> {
    let item = &intent.candidate.discovery.item_id;
    match &intent.judgment {
        PromotionJudgment::Duel {
            session_id,
            anchor,
            victor,
            command_id,
            response_ms,
        } => {
            engine.reserve_promoted_comparison(
                session_id,
                item,
                anchor,
                intent.rotation_quarters,
                *victor,
                command_id,
                *response_ms,
            )?;
        }
        PromotionJudgment::Favorite {
            session_id,
            command_id,
        } => {
            engine.reserve_promoted_favorite(session_id, item, command_id)?;
        }
    }
    Ok(())
}

fn commit_promotion(
    state: &mut EngineState,
    intent: &PromotionIntent,
    path: &Path,
) -> Result<CollectionId> {
    let session_id = intent.judgment.session_id();
    let collection = state.engine.session_collection(session_id)?;
    let root = state.engine.collection(collection)?.root;
    anyhow::ensure!(
        root == intent.collection_root,
        "promotion collection changed before admission"
    );
    let challenger =
        state
            .engine
            .admit(collection, path, &intent.candidate.discovery.provenance())?;
    let item = &intent.candidate.discovery.item_id;
    match &intent.judgment {
        PromotionJudgment::Duel {
            anchor,
            victor,
            command_id,
            response_ms,
            ..
        } => {
            if challenger == anchor.asset_id {
                state.engine.cancel_promoted_reservation(command_id)?;
            } else {
                state.engine.record_promoted_comparison(
                    session_id,
                    item,
                    anchor,
                    &challenger,
                    intent.rotation_quarters,
                    *victor,
                    command_id,
                    *response_ms,
                )?;
            }
        }
        PromotionJudgment::Favorite { command_id, .. } => {
            state
                .engine
                .set_promoted_favorite(session_id, item, &challenger, command_id)?;
        }
    }
    state.remote.seal_promoted(intent)?;
    Ok(collection)
}

fn reject_stream(state: &mut EngineState, events: &Sender<Event>, wake: &NativeWake) -> Result<()> {
    ensure_remote_prompt(state)?;
    state.remote.reject_offer_stream()?;
    state.prompt = None;
    forge_pair(state, events, wake)
}

fn lock_stream(state: &mut EngineState, events: &Sender<Event>, wake: &NativeWake) -> Result<()> {
    ensure_remote_prompt(state)?;
    state.remote.lock()?;
    publish(events, wake, Event::LockSettled(state.remote.summary()));
    Ok(())
}

fn unlock_stream(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    expected: &LockSummary,
) -> Result<()> {
    // Release is available even when the chamber has no pair.
    let summary = state.remote.summary();
    if summary.lock.as_ref() != Some(expected) {
        publish(events, wake, Event::LockSettled(summary));
        return Ok(());
    }
    state.remote.unlock()?;
    publish(events, wake, Event::LockSettled(state.remote.summary()));
    if state.prompt.is_none() && state.active.is_some() {
        forge_pair(state, events, wake)?;
    }
    Ok(())
}

fn configure_remote(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    config: &RemoteConfig,
) -> Result<()> {
    state.remote_probability = config.sample_probability;
    state.remote.reconfigure(config)?;
    if matches!(state.prompt.as_ref(), Some(LivePrompt::Remote { .. })) {
        state.prompt = None;
    }
    if state.prompt.is_none() && state.active.is_some() {
        forge_pair(state, events, wake)?;
    }
    publish(events, wake, Event::Remote(state.remote.summary()));
    Ok(())
}

fn service_remote(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    completion: Option<RemoteEffect>,
) {
    let result = match completion {
        Some(completion) => state.remote.settle(completion),
        None => state.remote.drive().map(|()| None),
    };
    match result {
        Ok(exhausted) => {
            if let Some(lock) = exhausted {
                publish(events, wake, Event::Exhausted(lock.title));
            }
            publish_foreground(events, wake, Event::Remote(state.remote.summary()));
            if state.prompt.is_none()
                && state.active.is_some()
                && let Err(error) = forge_pair(state, events, wake)
            {
                publish(events, wake, Event::RemoteFault(format!("{error:#}")));
            }
        }
        Err(error) => {
            state.remote.poison();
            publish(events, wake, Event::RemoteFault(format!("{error:#}")));
        }
    }
}

fn service_archive(
    state: &mut EngineState,
    events: &Sender<Event>,
    wake: &NativeWake,
    effect: ArchiveEffect,
) {
    let item = effect.intent.candidate.discovery.item_id.clone();
    let result = effect
        .result
        .map_err(anyhow::Error::msg)
        .and_then(|promotion| commit_promotion(state, &effect.intent, &promotion.path));
    match result {
        Ok(collection) => {
            if let Err(error) = state.remote.drive() {
                state.remote.poison();
                publish(events, wake, Event::RemoteFault(format!("{error:#}")));
            }
            publish_foreground(events, wake, Event::Remote(state.remote.summary()));
            if let Err(error) = refresh_collection(state, events, wake, collection) {
                publish(
                    events,
                    wake,
                    Event::ArchiveFault(format!("admitted archive could not refresh: {error:#}")),
                );
            }
        }
        Err(error) => {
            let message = format!("{error:#}");
            if let Err(store_error) = state.remote.promotion_failed(&item, &message) {
                publish(
                    events,
                    wake,
                    Event::ArchiveFault(format!("{message}; persistence fault: {store_error:#}")),
                );
            } else {
                publish(
                    events,
                    wake,
                    Event::ArchiveFault(format!("{message}; restart Picmash to retry")),
                );
            }
            publish_foreground(events, wake, Event::Remote(state.remote.summary()));
        }
    }
}

fn ensure_remote_prompt(state: &EngineState) -> Result<()> {
    if matches!(state.prompt.as_ref(), Some(LivePrompt::Remote { .. })) {
        Ok(())
    } else {
        bail!("this command requires the displayed remote challenger")
    }
}

fn elapsed_ms(born: Instant) -> u32 {
    u32::try_from(born.elapsed().as_millis()).unwrap_or(u32::MAX)
}

pub fn decode_thumbnail(path: &Path, rotation_quarters: u8, edge: u32) -> Result<Blade> {
    let image = decode_rgba(path, rotation_quarters)?;
    Ok(blade(if image.width().max(image.height()) <= edge {
        image
    } else {
        fitted_thumbnail(&image, edge, edge)
    }))
}

fn fitted_thumbnail(image: &RgbaImage, bound_width: u32, bound_height: u32) -> RgbaImage {
    let scale = (f64::from(bound_width.max(1)) / f64::from(image.width()))
        .min(f64::from(bound_height.max(1)) / f64::from(image.height()))
        .min(1.0);
    let width = (f64::from(image.width()) * scale).floor().max(1.0) as u32;
    let height = (f64::from(image.height()) * scale).floor().max(1.0) as u32;
    imageops::thumbnail(image, width, height)
}

fn decode_rgba(path: &Path, rotation_quarters: u8) -> Result<RgbaImage> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let image = canonical_image(&bytes).with_context(|| format!("decode {}", path.display()))?;
    let rgba = image.into_rgba8();
    Ok(match rotation_quarters % 4 {
        1 => imageops::rotate90(&rgba),
        2 => imageops::rotate180(&rgba),
        3 => imageops::rotate270(&rgba),
        _ => rgba,
    })
}

fn blade(image: RgbaImage) -> Blade {
    Blade {
        width: image.width() as usize,
        height: image.height() as usize,
        rgba: image.into_raw(),
    }
}

fn card_for<'a>(cards: &'a [Card], asset: &AssetId) -> Result<&'a Card> {
    cards
        .iter()
        .find(|card| &card.presentation.asset_id == asset)
        .context("prompt asset left the active catalog")
}

fn publish(events: &Sender<Event>, wake: &NativeWake, event: Event) {
    if events.send(event).is_ok() {
        let _woken = wake.request_repaint();
    }
}

fn publish_foreground(events: &Sender<Event>, wake: &NativeWake, event: Event) {
    if events.send(event).is_ok() {
        let _woken = wake.request_foreground_repaint();
    }
}

fn persist_collection(path: &Path, root: &Path) -> Result<()> {
    let mut file = AtomicWriteFile::open(path)
        .with_context(|| format!("stage active collection at {}", path.display()))?;
    file.write_all(&path_bytes(root))
        .with_context(|| format!("write active collection at {}", path.display()))?;
    file.commit()
        .with_context(|| format!("commit active collection at {}", path.display()))
}

fn restore_collection(path: &Path) -> Result<Option<PathBuf>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(path_from_bytes(bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("read active collection at {}", path.display()))
        }
    }
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().into_owned().into_bytes()
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt as _};
    PathBuf::from(OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
}
