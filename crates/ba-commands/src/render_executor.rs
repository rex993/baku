//! Actor-side render dispatch. The author owns the public job, session and
//! scratch. The lane owns device initialization, admission and rendering.
//! Local lanes use private files, a future remote executor must seal these into
//! an immutable bundle and materialize its results before returning.
use crate::{CommandContext, mirror::Delta};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{cell::RefCell, path::PathBuf, time::Instant};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Operation {
    Frame,
    Sequence,
    Sheet,
    Bake,
    BakeImage,
}

#[derive(Serialize, Deserialize)]
pub enum Scene {
    Exact { revision: u64, digest: u64 },
    Patch(Delta),
}

#[derive(Serialize, Deserialize)]
pub struct Task {
    pub op: Operation,
    pub params: Value,
    pub scene: Scene,
    pub scratch: PathBuf,
    pub config: BaConfig,
}

pub enum Outcome {
    Rendered(Value),
    /// Sync succeeded but the handler rejected the parameters before rendering.
    Rejected(CommandError),
    /// The replica did not match before rendering started. Never retry
    /// after dispatching pixels or losing the renderer's reply.
    NeedBase,
}

impl Outcome {
    /// None is the only retryable outcome: no render has been submitted.
    /// A handler rejection still acknowledges the delivered revision.
    fn reply(self) -> Option<Result<Value, CommandError>> {
        match self {
            Self::Rendered(value) => Some(Ok(value)),
            Self::Rejected(err) => Some(Err(err)),
            Self::NeedBase => None,
        }
    }
}

/// The local implementation leases a process through the owning actor.
/// A remote backend maps the same revision and operation to a sealed
/// bundle; Task and its host paths are deliberately not a network protocol.
pub trait RenderExecutor {
    /// Reserve a lane. True only if it still holds this connection's mirror.
    fn reserve(&mut self, config: &BaConfig) -> Result<bool, CommandError>;
    fn configure(&mut self, device: &str) -> Result<(), CommandError>;
    fn execute(&mut self, task: Task) -> Result<Outcome, CommandError>;
    fn tick(&mut self);
    /// The identity of the renderer that last ran a task for this session (GPU, driver, compute
    /// runtimes, Cycles devices), as that renderer reported it; None before the first. Never
    /// reserves or starts a renderer.
    fn identity(&self) -> Option<Value>;
}

thread_local! {
    static EXECUTOR: RefCell<Option<Box<dyn RenderExecutor>>> = const { RefCell::new(None) };
}
pub fn install(executor: Option<Box<dyn RenderExecutor>>) {
    EXECUTOR.with_borrow_mut(|slot| *slot = executor);
}
pub fn enabled() -> bool {
    EXECUTOR.with_borrow(Option::is_some)
}
pub fn tick() {
    EXECUTOR.with_borrow_mut(|e| {
        if let Some(e) = e {
            e.tick()
        }
    })
}
fn using<T>(
    f: impl FnOnce(&mut dyn RenderExecutor) -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    EXECUTOR.with_borrow_mut(|slot| {
        let executor = slot
            .as_deref_mut()
            .ok_or_else(|| CommandError::new(ErrorCode::InternalError, "renderer not installed"))?;
        let result = f(executor);
        // Also runs for a nested render, before the rest of a script.
        executor.tick();
        result
    })
}
/// [`RenderExecutor::identity`] of the installed executor; None in a session without one.
pub fn identity() -> Option<Option<Value>> {
    EXECUTOR.with_borrow(|e| e.as_ref().map(|e| e.identity()))
}
pub fn probe(config: &BaConfig) -> Result<(), CommandError> {
    using(|e| e.reserve(config).map(|_| ()))
}
pub fn configure(config: &BaConfig) -> Result<(), CommandError> {
    using(|e| e.configure(&config.cycles_device))
}

fn cleanup(result: std::io::Result<()>) {
    if let Err(err) = result
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("[baku] renderer scratch cleanup: {err}")
    }
}

/// Milliseconds of each dispatch phase, for the daemon log; the result's elapsed_ms is the
/// whole call (HandlerRegistry::run).
#[derive(Default)]
struct Phases {
    inputs: f64,
    reserve: f64,
    patch: Option<f64>,
    stage: Option<f64>,
    worker: Option<f64>,
}

fn since(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

pub fn dispatch(
    ctx: &mut CommandContext<'_>,
    op: Operation,
    params: &Value,
) -> Result<Value, CommandError> {
    let mut phases = Phases::default();
    let result = dispatch_timed(ctx, op, params, &mut phases);
    let fmt = |ms: Option<f64>| ms.map_or_else(|| "-".to_owned(), |ms| format!("{ms:.2}"));
    eprintln!(
        "[baku] render {op:?} {}: inputs {:.2} reserve {:.2} patch {} stage {} worker {} ms",
        match (&result, phases.stage) {
            (Err(_), _) => "failed",
            (Ok(_), Some(_)) => "exact",
            (Ok(_), None) => "patch",
        },
        phases.inputs,
        phases.reserve,
        fmt(phases.patch),
        fmt(phases.stage),
        fmt(phases.worker),
    );
    result
}

fn dispatch_timed(
    ctx: &mut CommandContext<'_>,
    op: Operation,
    params: &Value,
    phases: &mut Phases,
) -> Result<Value, CommandError> {
    let started = Instant::now();
    // Every operation that can introduce a cache fences the journal.
    // Re-inspect cache-bearing scenes before each dispatch: a formerly
    // baked simulation can become outdated after a parameter change.
    let state = &mut ctx.state;
    if !state.mirror.active() || state.inputs.has_cache() {
        state.mirror.invalidate();
        state.inputs.refresh(ctx.engine)?;
    }
    let verified = state.inputs.verify_render();
    phases.inputs = since(started);
    if let Err(error) = verified {
        state.mirror.invalidate();
        return Err(error);
    }
    let renderer = identity().flatten();
    let result = using(|executor| {
        let started = Instant::now();
        let same = executor.reserve(ctx.config)?;
        phases.reserve = since(started);
        let scratch = ctx.state.scratch_dir.clone();
        let task = |scene| Task {
            op,
            params: params.clone(),
            scene,
            scratch: scratch.clone(),
            config: ctx.config.clone(),
        };
        if same && let Some(delta) = ctx.state.mirror.delta() {
            let started = Instant::now();
            let outcome = executor.execute(task(Scene::Patch(delta)));
            phases.patch = Some(since(started));
            if let Some(reply) = outcome?.reply() {
                return Ok(reply);
            }
        }
        ctx.state.mirror.invalidate();
        let started = Instant::now();
        let path = scratch.join(".render.blend");
        let pixels = scratch.join(".render-pixels");
        let staged = (|| {
            crate::render_flush::prepare(ctx.engine)?;
            ctx.state.inputs.refresh(ctx.engine)?;
            let bytes = ctx
                .engine
                .file_save_exact_bytes(&path)
                .map_err(crate::handlers::session::map_shim_err)?;
            let digest = crate::blend_digest::digest_blend(&bytes, &[])
                .map_err(|e| CommandError::new(ErrorCode::InvalidState, e))?
                .global;
            std::fs::write(&path, bytes).map_err(|e| {
                CommandError::new(ErrorCode::InternalError, format!("stage render scene: {e}"))
            })?;
            crate::render_bake::capture_scoped(&pixels)?;
            ctx.state.inputs.verify_render()?;
            phases.stage = Some(since(started));
            let started = Instant::now();
            let outcome = executor.execute(task(Scene::Exact {
                revision: ctx.state.mirror.revision(),
                digest,
            }));
            phases.worker = Some(since(started));
            outcome?.reply().ok_or_else(|| {
                CommandError::new(ErrorCode::InternalError, "Renderer refused exact scene")
            })
        })();
        cleanup(std::fs::remove_file(&path));
        cleanup(std::fs::remove_dir_all(&pixels));
        staged
    });
    // A different renderer took over (another GPU, driver or runtime): a recipe probed before
    // this render may not record what the new one produced.
    if renderer.is_some() && identity().flatten() != renderer {
        ctx.state.producer_generation = ctx.state.producer_generation.wrapping_add(1);
    }
    match result {
        Ok(reply) => {
            ctx.state.mirror.acknowledge();
            reply
        }
        Err(err) => {
            ctx.state.mirror.invalidate();
            Err(err)
        }
    }
}

pub fn bake(
    ctx: &mut CommandContext<'_>,
    name: &str,
    args: &Value,
    overrides: &Value,
) -> Result<Value, CommandError> {
    let op = match name {
        "object.bake" => Operation::Bake,
        "object.bake_image" => Operation::BakeImage,
        _ => {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                "Unknown bake operation",
            ));
        }
    };
    crate::render_bake::validate_op(ctx.engine, name, args, overrides)?;
    ctx.state.mirror.invalidate();
    let raw = dispatch(
        ctx,
        op,
        &serde_json::json!({"args":args,"overrides":overrides}),
    )?;
    ctx.state.mirror.invalidate();
    if raw["ok"] == true && raw["polled"] == true {
        let dir = ctx.state.scratch_dir.join(".baked-pixels");
        let result = crate::render_bake::restore(&dir);
        cleanup(std::fs::remove_dir_all(&dir));
        result?;
    }
    Ok(raw)
}
