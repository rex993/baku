//! A task recipe's producer fingerprint names the GPU renderer that last ran this session's
//! renders, read from the executor and never by reserving one.
//!
//! Round-3 review of #163: on 93ff7c73 \`session.info {producer}\` reserved, and when none was
//! warm started, a GPU renderer to read its identity. With the residency pool full that blocked
//! the producer's actor and failed with SESSION_CAPACITY, and it could evict another document's
//! warm worker; the identity it read left out the driver and compute runtime versions. Here a
//! stub executor stands for a full pool (every reservation is refused and counted) and reports
//! the identity a renderer would: no reservation may happen, the identity keys the recipe, and a
//! different renderer fences a probe taken before it rendered.
//! CPU only: the stub renders nothing.
#![cfg(feature = "script")]

use ba_commands::render_executor::{self, Outcome, RenderExecutor, Task};
use ba_commands::{HandlerRegistry, SessionState};
use ba_protocol::{BaConfig, CommandError, ErrorCode};
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        let mut session = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new("recipe-producer"),
            cfg: BaConfig::default(),
        };
        session.ok("session.reset", json!({}));
        session
    }

    fn call(&mut self, cmd: &str, params: Value) -> Result<Value, CommandError> {
        self.handlers.dispatch(
            cmd,
            &params,
            self.eng,
            &mut self.state,
            &mut self.cfg,
            &self.specs,
        )
    }

    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.call(cmd, params.clone())
            .unwrap_or_else(|error| panic!("{cmd} {params} failed: {error:?}"))
    }

    fn producer(&mut self) -> Value {
        self.ok("session.info", json!({"producer": true}))["producer"].clone()
    }
}

/// A GPU renderer pool as the author sees it. \`full\` refuses every reservation as a pool held by
/// busy workers does; a task that runs makes \`next\` the identity of the last renderer.
#[derive(Clone, Default)]
struct Pool {
    full: Rc<Cell<bool>>,
    reserved: Rc<Cell<usize>>,
    next: Rc<RefCell<Value>>,
    last: Rc<RefCell<Option<Value>>>,
}

impl RenderExecutor for Pool {
    fn reserve(&mut self, _config: &BaConfig) -> Result<bool, CommandError> {
        self.reserved.set(self.reserved.get() + 1);
        if self.full.get() {
            return Err(CommandError::new(
                ErrorCode::SessionCapacity,
                "all 1 GPU residency slots are held",
            ));
        }
        Ok(false)
    }

    fn configure(&mut self, _device: &str) -> Result<(), CommandError> {
        Ok(())
    }

    fn execute(&mut self, _task: Task) -> Result<Outcome, CommandError> {
        *self.last.borrow_mut() = Some(self.next.borrow().clone());
        Ok(Outcome::Rendered(json!({"ok": true})))
    }

    fn tick(&mut self) {}

    fn identity(&self) -> Option<Value> {
        self.last.borrow().clone()
    }
}

/// Clears the stub even when an assertion fails: every test shares one engine thread.
struct Installed;

impl Installed {
    fn new(pool: &Pool) -> Self {
        render_executor::install(Some(Box::new(pool.clone())));
        Self
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        render_executor::install(None);
    }
}

/// What a renderer reports: GPU, Cycles devices, driver and runtimes. Only \`cuda\` varies here.
fn renderer(cuda: i64) -> Value {
    json!({
        "gpu": ["VULKAN", "NVIDIA", "NVIDIA GeForce RTX 5090", "NVIDIA 580.82.07"],
        "cycles": {"compute_device_type": "OPTIX", "devices": ["CUDA_NVIDIA GeForce RTX 5090_0000:01:00_OptiX"]},
        "driver": {
            "nvidia": {"module": "NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.82.07", "driver": "580.82.07", "cuda": cuda},
            "runtimes": [],
            "os": null
        }
    })
}

#[test]
fn a_full_gpu_pool_never_blocks_or_fails_a_fingerprint() {
    shared_engine(|eng| {
        let mut session = Session::new(eng);
        let cpu = session.producer();
        let pool = Pool::default();
        pool.full.set(true);
        let _installed = Installed::new(&pool);
        let gpu = session.producer();
        assert_eq!(
            pool.reserved.get(),
            0,
            "fingerprinting reserved a GPU renderer"
        );
        assert_ne!(
            gpu["gpu"], cpu["gpu"],
            "a GPU session that has not rendered on a GPU yet is not a CPU-only session"
        );
        assert_eq!(gpu["content"], cpu["content"], "{gpu} {cpu}");
    });
}

#[test]
fn the_last_renderer_keys_a_recipe_and_another_one_fences_its_record() {
    shared_engine(|eng| {
        let mut session = Session::new(eng);
        let pool = Pool::default();
        *pool.next.borrow_mut() = renderer(12090);
        let _installed = Installed::new(&pool);
        let render = |session: &mut Session| {
            session.ok("render.frame", json!({"engine": "BLENDER_EEVEE"}));
        };

        // A probe before the session's first GPU render may be recorded after it: same fence.
        let before = session.producer();
        assert_eq!(
            before["renderer"],
            "gpu session, nothing rendered on a GPU yet"
        );
        render(&mut session);
        let first = session.producer();
        assert_eq!(first["renderer"], renderer(12090));
        assert_ne!(first["gpu"], before["gpu"], "the renderer keys the recipe");
        assert_eq!(first["content"], before["content"]);
        assert_eq!(
            first["fence"], before["fence"],
            "the first renderer must not fence a probe"
        );

        // The same renderer again changes nothing.
        render(&mut session);
        assert_eq!(session.producer(), first);

        // A driver or runtime update alone (same GPU, same GPU version string) is another
        // renderer: another key, and a record across it is refused.
        *pool.next.borrow_mut() = renderer(12080);
        render(&mut session);
        let updated = session.producer();
        assert_ne!(
            updated["gpu"], first["gpu"],
            "a CUDA runtime change kept the key"
        );
        assert_eq!(updated["content"], first["content"]);
        assert_ne!(
            updated["fence"], first["fence"],
            "a record across a renderer change was not fenced"
        );
        assert_eq!(
            pool.reserved.get(),
            3,
            "one reservation per render, none to fingerprint"
        );
    });
}

#[test]
fn a_renderer_that_cannot_identify_itself_refuses_the_recipe() {
    shared_engine(|eng| {
        let mut session = Session::new(eng);
        let pool = Pool::default();
        *pool.next.borrow_mut() = json!({"error": "read /proc/self/maps: denied"});
        let _installed = Installed::new(&pool);
        session.ok("render.frame", json!({"engine": "BLENDER_EEVEE"}));
        let error = session
            .call("session.info", json!({"producer": true}))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidState, "{error:?}");
        assert!(error.message.contains("/proc/self/maps"), "{error:?}");
    });
}

/// The Cycles devices a renderer reports come from the add-on preferences Blender renders with.
/// On the CPU the compute device type is NONE and no GPU device is switched on.
#[test]
fn cycles_devices_read_the_add_on_preferences() {
    shared_engine(|eng| {
        eng.cycles_set_device("CPU")
            .expect("resolve the CPU device");
        let devices = ba_commands::handlers::render::enabled_cycles_devices().unwrap();
        assert_eq!(
            devices,
            json!({"compute_device_type": "NONE", "devices": []})
        );
    });
}
