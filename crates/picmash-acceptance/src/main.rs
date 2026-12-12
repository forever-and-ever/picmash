mod showcase;
mod specimen;

use anyhow::{Context as _, bail, ensure};
use egui_demo::Showcase;
use egui_tester::{
    AppCommand, Application, ArtifactStem, Button, Error, Graphics, Key, Modifiers, Network, Probe,
    Result, Testbed, WindowQuery, demand,
};
use image::{ImageFormat, Rgba, RgbaImage};
use picmash as _;
use picmash_contract::{Side, Target, Turn, UI_FINGERPRINT};
use serde::Deserialize;
use specimen::Specimen;
use std::{
    env,
    io::{self, Cursor},
    path::{Path, PathBuf},
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(8);
const STARTUP: Duration = Duration::from_secs(45);
const TITLE: &str = "picmash";
const WITNESS: &str = "probes/picmash.observations";
const FILM: ArtifactStem = ArtifactStem::literal("picmash-showcase");

#[derive(Debug, Deserialize)]
struct Observation {
    contract: String,
    mode: String,
    busy: bool,
    status: String,
    collection: Option<String>,
    visible_assets: usize,
    browse_visible: usize,
    favorites: usize,
    duels: u64,
    pair_ready: bool,
    remote_pair: bool,
    remote_ready: usize,
    remote_promoting: usize,
    stream_locked: bool,
    pair_rotations: Option<[u8; 2]>,
    pair_files: Option<[String; 2]>,
    images_per_row: u16,
    tiles_wanting: Option<usize>,
    thumbnails_faulted: bool,
    viewer_open: bool,
    viewer_ready: bool,
    guide_open: bool,
    settings_open: bool,
    text_edit_focused: bool,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse()?;
    let binary = env::var_os("PICMASH_ACCEPTANCE_BINARY")
        .map(PathBuf::from)
        .context("PICMASH_ACCEPTANCE_BINARY must name the instrumented Picmash binary")?;
    ensure!(
        binary.is_file(),
        "Picmash binary not found: {}",
        binary.display()
    );
    let mut testbed = Testbed::builder();
    if let Some(artifacts) = &cli.artifacts {
        testbed = testbed.failure_artifacts(artifacts);
    }
    let Some(take) = cli.take else {
        let id = testbed.run(|testbed| {
            accept(testbed, &binary, cli.artifacts.as_deref())?;
            Ok(testbed.id().to_owned())
        })?;
        println!("picmash acceptance passed under {id}");
        return Ok(());
    };
    let specimen = Specimen::gather()?;
    let showcase = take.showcase()?;
    let showcase =
        testbed.run(|testbed| showcase::perform(testbed, &binary, &specimen, showcase))?;
    for artifact in showcase
        .publish()?
        .into_iter()
        .chain([specimen.credit(take.directory())?])
    {
        println!("{}", artifact.display());
    }
    Ok(())
}

/// One invocation: the acceptance suite, or a showcase take.
struct Cli {
    artifacts: Option<PathBuf>,
    take: Option<Take>,
}

impl Cli {
    fn parse() -> anyhow::Result<Self> {
        let mut arguments = env::args_os().skip(1);
        let mut cli = Self {
            artifacts: None,
            take: None,
        };
        while let Some(option) = arguments.next() {
            let mut directory = || {
                arguments
                    .next()
                    .map(PathBuf::from)
                    .with_context(|| format!("{} requires a directory", option.display()))
            };
            let take = match option.to_str() {
                Some("--artifacts") => {
                    cli.artifacts = Some(directory()?);
                    continue;
                }
                Some("--stills") => Take::Stills(directory()?),
                Some("--film") => Take::Film(directory()?),
                _ => bail!(
                    "unknown option {}; use --artifacts DIR, --stills DIR, or --film DIR",
                    option.display()
                ),
            };
            ensure!(
                cli.take.replace(take).is_none(),
                "a showcase is one take: --stills or --film"
            );
        }
        Ok(cli)
    }
}

/// A showcase take: its stills alone, or its stills and its film.
enum Take {
    Stills(PathBuf),
    Film(PathBuf),
}

impl Take {
    fn showcase(&self) -> Result<Showcase> {
        match self {
            Self::Stills(directory) => Showcase::stills(directory),
            Self::Film(directory) => Showcase::film(directory, &FILM),
        }
    }

    fn directory(&self) -> &Path {
        match self {
            Self::Stills(directory) | Self::Film(directory) => directory,
        }
    }
}

fn accept(testbed: &Testbed, binary: &Path, artifacts: Option<&Path>) -> Result<()> {
    seed(testbed)?;
    empty_session(testbed, binary, artifacts)?;
    first_session(testbed, binary, artifacts)?;
    restored_session(testbed, binary, artifacts)?;
    remote_session(testbed, binary, artifacts)
}

fn empty_session(testbed: &Testbed, binary: &Path, artifacts: Option<&Path>) -> Result<()> {
    let app = launch(testbed, binary, false)?;
    let session = testbed.x11_session(
        &app,
        WindowQuery::title_exact(TITLE),
        Duration::from_secs(20),
    )?;
    session.focus()?;
    let mut probe: Probe<Observation> = app.witness()?.typed();
    let _presented = probe.wait_surface_presented(&app, STARTUP)?;
    let empty = probe.wait(&app, WAIT, "empty first contact", |frame| {
        !frame.state.busy && frame.state.collection.is_none() && !frame.state.pair_ready
    })?;
    demand(
        empty.state.visible_assets == 0 && empty.state.favorites == 0 && empty.state.duels == 0,
        "empty first contact projected collection state",
    )?;
    let target = Target::OpenCollection.to_string();
    let _open = probe.wait_anchor(&app, &target, WAIT)?;
    capture(&session, artifacts, "picmash-first-contact.png")?;
    app.terminate()?;
    Ok(())
}

fn first_session(testbed: &Testbed, binary: &Path, artifacts: Option<&Path>) -> Result<()> {
    let app = launch(testbed, binary, true)?;
    let session = testbed.x11_session(
        &app,
        WindowQuery::title_exact(TITLE),
        Duration::from_secs(20),
    )?;
    session.focus()?;
    let mut probe: Probe<Observation> = app.witness()?.typed();
    let _presented = probe.wait_surface_presented(&app, STARTUP)?;
    let ready = probe.wait(&app, STARTUP, "four-image comparison", |frame| {
        !frame.state.busy && frame.state.pair_ready && frame.state.visible_assets == 4
    })?;
    demand(
        ready.state.contract == UI_FINGERPRINT,
        "UI contract mismatch",
    )?;
    demand(
        ready.state.mode == "compare",
        "Picmash did not open in Compare",
    )?;
    demand(
        ready.state.collection.is_some(),
        "collection path was not projected",
    )?;
    demand(!ready.state.guide_open, "Help opened without an intent")?;
    demand(
        !ready.state.settings_open,
        "Settings opened without an intent",
    )?;
    demand(
        !ready.state.text_edit_focused,
        "a hidden editor stole keyboard focus",
    )?;
    capture(&session, artifacts, "picmash-compare.png")?;

    let _help_key = session.key(Key::Function(1))?;
    let _guide = probe.wait(&app, WAIT, "generated command guide", |frame| {
        frame.state.guide_open
    })?;
    let _escape = session.key(Key::Escape)?;
    let _guide_closed = probe.wait(&app, WAIT, "closed command guide", |frame| {
        !frame.state.guide_open
    })?;
    let _settings_key = session.key(Key::Function(2))?;
    let _settings = probe.wait(&app, WAIT, "application settings", |frame| {
        frame.state.settings_open
    })?;
    let font_scale = probe.wait_anchor(&app, "eternalist.settings.entry/font_scale", WAIT)?;
    let (x, y) = font_scale.center();
    let _large = session.click(x, y, Button::Primary)?;
    let _large_frame = probe.wait_fresh(&app, WAIT)?;
    let _extra_large = session.key(Key::End)?;
    let _extra_large_frame = probe.wait_fresh(&app, WAIT)?;
    let _escape = session.key(Key::Escape)?;
    let _settings_closed = probe.wait(&app, WAIT, "closed settings", |frame| {
        !frame.state.settings_open
    })?;

    click(&session, &app, &mut probe, Target::Favorite(Side::Left))?;
    let _favorited = probe.wait(&app, WAIT, "favorite to persist", |frame| {
        frame.state.favorites == 1 && frame.state.pair_ready
    })?;

    click(
        &session,
        &app,
        &mut probe,
        Target::Rotate(Side::Left, Turn::Clockwise),
    )?;
    let _rotated = probe.wait(&app, STARTUP, "rotated comparison", |frame| {
        !frame.state.busy
            && frame.state.pair_ready
            && frame
                .state
                .pair_rotations
                .is_some_and(|rotations| rotations.contains(&1))
    })?;

    click(&session, &app, &mut probe, Target::ChoiceKey(Side::Left))?;
    let _judged = probe.wait(&app, STARTUP, "recorded duel", |frame| {
        !frame.state.busy && frame.state.pair_ready && frame.state.duels == 1
    })?;

    click(&session, &app, &mut probe, Target::Hide(Side::Right))?;
    let hidden = probe.wait(&app, STARTUP, "withdrawn image", |frame| {
        !frame.state.busy && frame.state.pair_ready && frame.state.visible_assets == 3
    })?;

    check_evidence(&hidden.state, "after hiding")?;

    click(&session, &app, &mut probe, Target::BrowseMode)?;
    let browsed = probe.wait(&app, WAIT, "collection browser developed", |frame| {
        frame.state.mode == "browse"
            && !frame.state.busy
            && (frame.state.thumbnails_faulted || frame.state.tiles_wanting == Some(0))
    })?;
    demand(
        !browsed.state.thumbnails_faulted,
        format!("browser thumbnails faulted: {}", browsed.state.status),
    )?;
    demand(
        !browsed.state.status.starts_with("FAULT"),
        format!("browser opened in fault: {}", browsed.state.status),
    )?;
    let browser_target = Target::Browser.to_string();
    let _browser = probe.wait_anchor(&app, &browser_target, WAIT)?;
    let tile_target = Target::BrowseTile.to_string();
    let tile = probe.wait_anchor(&app, &tile_target, WAIT)?;
    let (x, y) = tile.center();
    let _hovered = session.move_to(x, y)?;
    for _frame in 0..4 {
        let _fresh = probe.wait_fresh(&app, WAIT)?;
    }
    capture(&session, artifacts, "picmash-browse.png")?;
    let _opened = session.click(x, y, Button::Primary)?;
    let viewer = probe.wait(&app, STARTUP, "full-image viewer", |frame| {
        frame.state.viewer_open && frame.state.viewer_ready
    })?;
    demand(
        viewer.state.images_per_row == 5,
        "browser did not preserve its configured density",
    )?;
    let _surface = probe.wait_anchor(&app, &Target::Viewer.to_string(), WAIT)?;
    let _copy = probe.wait_anchor(&app, &Target::ViewerCopy.to_string(), WAIT)?;
    let _close = probe.wait_anchor(&app, &Target::ViewerClose.to_string(), WAIT)?;
    for _frame in 0..2 {
        let _fresh = probe.wait_fresh(&app, WAIT)?;
    }
    capture(&session, artifacts, "picmash-viewer.png")?;
    let _copy_key = session.key(Key::Character('c'))?;
    let _copied = probe.wait(&app, WAIT, "image copied", |frame| {
        frame.state.status == "IMAGE COPIED"
    })?;
    click(&session, &app, &mut probe, Target::ViewerClose)?;
    let _closed = probe.wait(&app, WAIT, "closed full-image viewer", |frame| {
        !frame.state.viewer_open
    })?;
    app.terminate()?;
    Ok(())
}

fn check_evidence(state: &Observation, phase: &str) -> Result<()> {
    let counts = (state.visible_assets, state.favorites, state.duels);
    demand(
        state.pair_ready && counts == (3, 1, 1),
        format!(
            "{phase}: expected a pair, 3 visible assets, 1 favorite and 1 duel; got pair={}, counts={counts:?}, status={}",
            state.pair_ready, state.status
        ),
    )
}

fn restored_session(testbed: &Testbed, binary: &Path, artifacts: Option<&Path>) -> Result<()> {
    let app = launch(testbed, binary, false)?;
    let session = testbed.x11_session(
        &app,
        WindowQuery::title_exact(TITLE),
        Duration::from_secs(20),
    )?;
    session.focus()?;
    let mut probe: Probe<Observation> = app.witness()?.typed();
    let _presented = probe.wait_surface_presented(&app, STARTUP)?;
    // The worker publishes the catalog before the pair. Once it is idle
    // the counts are final; a mismatch cannot be cured by waiting.
    let restored = probe.wait_checked(&app, STARTUP, "collection restore", |frame| {
        if frame.state.busy {
            Err(frame.state.status.clone())
        } else {
            Ok(())
        }
    })?;
    check_evidence(&restored.state, "after restart")?;
    demand(
        restored.state.contract == UI_FINGERPRINT,
        "restored UI contract mismatch",
    )?;
    capture(&session, artifacts, "picmash-restored.png")?;
    app.terminate()?;
    Ok(())
}

fn remote_session(testbed: &Testbed, binary: &Path, artifacts: Option<&Path>) -> Result<()> {
    let config = format!(
        r#"living_water = true
images_per_row = 5

[remote]
enabled = true
sample_probability = 1.0
reservoir_capacity = 1
metadata_capacity = 8

[[remote.sources]]
weight = 1.0
import_policy = "not_x"
scan_interval_seconds = 15

[remote.sources.upstream]
type = "local_directory"

[remote.sources.upstream.settings]
root = "{}"
recurse = true
filters = {{ min_shortest_edge = 400 }}
"#,
        Testbed::guest_path("remote").display()
    );
    let _config = testbed.write_private("xdg/config/picmash/picmash.toml", config.as_bytes())?;
    let app = launch(testbed, binary, false)?;
    let session = testbed.x11_session(
        &app,
        WindowQuery::title_exact(TITLE),
        Duration::from_secs(20),
    )?;
    session.focus()?;
    let mut probe: Probe<Observation> = app.witness()?.typed();
    let _presented = probe.wait_surface_presented(&app, STARTUP)?;
    let ready = probe.wait(&app, STARTUP, "bounded remote reservoir", |frame| {
        !frame.state.busy && frame.state.pair_ready && frame.state.remote_ready == 1
    })?;
    demand(
        !ready.state.remote_pair,
        "remote work interrupted a live pair",
    )?;
    click(&session, &app, &mut probe, Target::Choice(Side::Left))?;
    let challenger = probe.wait(&app, STARTUP, "remote challenger", |frame| {
        !frame.state.busy && frame.state.remote_pair
    })?;
    let key = challenger.anchor(&Target::ChoiceKey(Side::Right).to_string());
    let reject = challenger.anchor(&Target::RejectStream(Side::Right).to_string());
    demand(
        key.zip(reject)
            .is_some_and(|(key, reject)| key.rect[2] <= reject.rect[0]),
        format!("challenger controls overlap or are missing: {key:?} {reject:?}"),
    )?;
    demand(
        challenger.state.remote_ready == 1,
        "displayed challenger escaped the reservoir bound",
    )?;
    let _stream = probe.wait_anchor(&app, &Target::RejectStream(Side::Right).to_string(), WAIT)?;
    let _lock = session.key(Key::Character('l'))?;
    let _locked = probe.wait(&app, WAIT, "stream lock", |frame| {
        frame.state.stream_locked && frame.state.remote_pair
    })?;
    for _frame in 0..4 {
        let _fresh = probe.wait_fresh(&app, WAIT)?;
    }
    capture(&session, artifacts, "picmash-locked.png")?;
    // The locked thread holds one image: rejecting it leaves the chamber
    // waiting until a focused rescan finds the thread exhausted.
    let _rejected = session.key(Key::Character('x'))?;
    let _released = probe.wait(
        &app,
        STARTUP,
        "exhausted stream releasing its lock",
        |frame| !frame.state.busy && frame.state.pair_ready && !frame.state.stream_locked,
    )?;
    let next_ready = probe.wait(&app, STARTUP, "candidate after image rejection", |frame| {
        !frame.state.busy && frame.state.pair_ready && frame.state.remote_ready == 1
    })?;
    if !next_ready.state.remote_pair {
        click(&session, &app, &mut probe, Target::Choice(Side::Left))?;
    }
    let _next = probe.wait(&app, STARTUP, "challenger after image rejection", |frame| {
        !frame.state.busy && frame.state.remote_pair
    })?;
    let _rejected_stream = session.chord(Modifiers::ALT, Key::Character('j'))?;
    let _stream_retired = probe.wait(&app, WAIT, "stream rejection", |frame| {
        !frame.state.busy && frame.state.pair_ready && !frame.state.remote_pair
    })?;
    let final_ready = probe.wait(&app, STARTUP, "candidate after stream rejection", |frame| {
        !frame.state.busy && frame.state.pair_ready && frame.state.remote_ready == 1
    })?;
    if !final_ready.state.remote_pair {
        click(&session, &app, &mut probe, Target::Choice(Side::Left))?;
    }
    let _final = probe.wait(
        &app,
        STARTUP,
        "challenger after stream rejection",
        |frame| !frame.state.busy && frame.state.remote_pair,
    )?;
    for _frame in 0..4 {
        let _fresh = probe.wait_fresh(&app, WAIT)?;
    }
    capture(&session, artifacts, "picmash-remote.png")?;
    click(&session, &app, &mut probe, Target::Choice(Side::Right))?;
    let advanced = probe.wait(&app, WAIT, "background archive admission", |frame| {
        frame.state.status.starts_with("FAULT")
            || (!frame.state.busy && frame.state.pair_ready && frame.state.remote_promoting == 1)
    })?;
    demand(
        !advanced.state.status.starts_with("FAULT"),
        format!("admission faulted: {}", advanced.state.status),
    )?;
    drop(probe);
    drop(session);
    app.terminate()?;

    let app = launch(testbed, binary, false)?;
    let session = testbed.x11_session(
        &app,
        WindowQuery::title_exact(TITLE),
        Duration::from_secs(20),
    )?;
    session.focus()?;
    let mut probe: Probe<Observation> = app.witness()?.typed();
    let _presented = probe.wait_surface_presented(&app, STARTUP)?;
    let promoted = probe.wait(&app, STARTUP, "promoted remote challenger", |frame| {
        frame.state.status.starts_with("FAULT")
            || (!frame.state.busy
                && !frame.state.remote_pair
                && frame.state.visible_assets == 4
                && frame.state.duels == 5
                && frame.state.remote_promoting == 0)
    })?;
    demand(
        !promoted.state.status.starts_with("FAULT"),
        format!("promotion faulted: {}", promoted.state.status),
    )?;
    let imported = testbed.private_path("collection/.picmash-imported")?;
    demand(
        contains_jxl(&imported)?,
        "remote promotion did not materialize canonical JPEG XL",
    )?;
    click(&session, &app, &mut probe, Target::BrowseMode)?;
    let everything = promoted.state.visible_assets;
    let _browsing = probe.wait(&app, WAIT, "browser over every image", |frame| {
        frame.state.mode == "browse" && frame.state.browse_visible == everything
    })?;
    click(&session, &app, &mut probe, Target::ScopeSource(0))?;
    let _source = probe.wait(&app, WAIT, "browser scoped to the remote source", |frame| {
        frame.state.browse_visible == 1
    })?;
    click(&session, &app, &mut probe, Target::ScopeStream(0))?;
    let _stream = probe.wait(
        &app,
        WAIT,
        "browser scoped to the promoted thread",
        |frame| frame.state.browse_visible == 1,
    )?;
    for _frame in 0..4 {
        let _fresh = probe.wait_fresh(&app, WAIT)?;
    }
    capture(&session, artifacts, "picmash-scope.png")?;
    click(&session, &app, &mut probe, Target::BrowseTile)?;
    let _viewing = probe.wait(&app, WAIT, "promoted image in the viewer", |frame| {
        frame.state.viewer_open && frame.state.viewer_ready
    })?;
    capture(&session, artifacts, "picmash-provenance.png")?;
    click(&session, &app, &mut probe, Target::ViewerStream)?;
    let _thread = probe.wait(&app, WAIT, "viewer handing over to its thread", |frame| {
        !frame.state.viewer_open && frame.state.browse_visible == 1
    })?;
    click(&session, &app, &mut probe, Target::ScopeUnsourced)?;
    let _unsourced = probe.wait(
        &app,
        WAIT,
        "browser scoped to images from no source",
        |frame| frame.state.browse_visible == everything - 1,
    )?;
    app.terminate()?;
    Ok(())
}

fn launch<'a>(
    testbed: &'a Testbed,
    binary: &Path,
    with_collection: bool,
) -> Result<Application<'a>> {
    let mut command = AppCommand::new(binary)
        .witness(WITNESS)
        .graphics(Graphics::Software)
        .network(Network::Deny)
        .runtime(Duration::from_secs(90));
    if with_collection {
        command = command.arg(Testbed::guest_path("collection"));
    }
    testbed.launch(command)
}

fn click(
    session: &egui_tester::X11Session<'_, '_>,
    app: &Application<'_>,
    probe: &mut Probe<Observation>,
    target: Target,
) -> Result<()> {
    let target = target.to_string();
    let anchor = probe.wait_anchor(app, &target, WAIT)?;
    let (x, y) = anchor.center();
    let _clicked = session.click(x, y, Button::Primary)?;
    Ok(())
}

fn capture(
    session: &egui_tester::X11Session<'_, '_>,
    artifacts: Option<&Path>,
    name: &str,
) -> Result<()> {
    if let Some(artifacts) = artifacts {
        std::fs::create_dir_all(artifacts).map_err(|source| Error::Io {
            operation: "create acceptance artifacts",
            path: artifacts.to_owned(),
            source,
        })?;
        session.capture()?.save_png(artifacts.join(name))?;
    }
    Ok(())
}

fn seed(testbed: &Testbed) -> Result<()> {
    let _collection = testbed.create_private_dir("collection")?;
    for (index, dimensions) in [(720, 960), (1_100, 680), (820, 820), (640, 1_040)]
        .into_iter()
        .enumerate()
    {
        let path = format!("collection/{index}.png");
        let bytes = fixture(&path, index as u8, dimensions)?;
        let _written = testbed.write_private(&path, &bytes)?;
        let _copy = testbed.write_private(format!("collection/{index}-copy.png"), &bytes)?;
    }
    for (thread, seed) in [("thread-a", 19), ("thread-b", 23), ("thread-c", 29)] {
        let _thread = testbed.create_private_dir(format!("remote/{thread}"))?;
        let path = format!("remote/{thread}/challenger.png");
        // A narrow portrait leaves less room than the full challenger rail.
        let remote = fixture(&path, seed, (400, 2_000))?;
        let _written = testbed.write_private(&path, remote)?;
    }
    Ok(())
}

fn contains_jxl(root: &Path) -> Result<bool> {
    let survey = |path: &Path| {
        std::fs::read_dir(path).map_err(|source| Error::Io {
            operation: "survey imported archive",
            path: path.to_owned(),
            source,
        })
    };
    if !root.is_dir() {
        return Ok(false);
    }
    for source in survey(root)? {
        let source = source
            .map_err(|source| Error::Io {
                operation: "survey imported archive",
                path: root.to_owned(),
                source,
            })?
            .path();
        if source.is_dir()
            && survey(&source)?.any(|entry| {
                entry.is_ok_and(|entry| {
                    entry
                        .path()
                        .extension()
                        .and_then(|extension| extension.to_str())
                        == Some("jxl")
                })
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn fixture(path: &str, seed: u8, (width, height): (u32, u32)) -> Result<Vec<u8>> {
    let mut image = RgbaImage::new(width, height);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        let band = ((x / 48 + y / 52 + u32::from(seed)) % 4) as u8;
        let radial = (((x.abs_diff(width / 2) + y.abs_diff(height / 2)) / 7) % 180) as u8;
        *pixel = Rgba([
            36_u8
                .saturating_add(seed.saturating_mul(41))
                .saturating_add(radial / 3),
            24_u8.saturating_add(band.saturating_mul(34)),
            18_u8.saturating_add((3 - band).saturating_mul(29)),
            255,
        ]);
    }
    let mut bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .map_err(|error| Error::Io {
            operation: "encode fixture",
            path: path.into(),
            source: io::Error::other(error),
        })?;
    Ok(bytes)
}
