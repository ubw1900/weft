use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow, ensure};
use gpui::{BackgroundExecutor, Task};
use rand::RngCore as _;
use serde::Deserialize;
use serde_json::Value;
use wasmtime::{
    Caller, Config, Engine, Instance, Linker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, UpdateDeadline, WasmParams, WasmResults,
};

use super::codemode_tool::StoreChanges;

const WASM: &[u8] = include_bytes!("../../vendor/quickjs-wasi/quickjs.wasm");
const PRELUDE: &str = include_str!("codemode_prelude.js");
pub(super) const MAX_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
pub(super) const CONCURRENT_CALLS: usize = 4;
const HEAP_BYTES: i32 = 32 * 1024 * 1024;
static MODULE: OnceLock<Result<Module, String>> = OnceLock::new();
static SANDBOX_SLOTS: async_lock::Semaphore = async_lock::Semaphore::new(2);

#[derive(Deserialize)]
pub(super) struct Request {
    pub id: u32,
    pub kind: String,
    pub payload: String,
}

pub(super) struct Reply {
    pub id: u32,
    pub result: Result<Value, String>,
}

#[derive(Deserialize)]
pub(super) struct Batch {
    #[serde(skip)]
    pub handled_reply: bool,
    pub requests: Vec<Request>,
    pub output: Vec<String>,
    pub truncated: bool,
    pub done: Option<Outcome>,
    pub waiting: bool,
}

#[derive(Deserialize)]
pub(super) struct Outcome {
    pub writes: Option<StoreChanges>,
    pub error: Option<String>,
}

struct Execution {
    deadline: Instant,
    stopped: AtomicBool,
}

impl Execution {
    fn interrupted(&self) -> bool {
        self.stopped.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }
}

pub(super) struct Sandbox {
    pub batches: async_channel::Receiver<Result<Batch>>,
    pub replies: async_channel::Sender<Reply>,
    execution: Arc<Execution>,
    _worker: Task<()>,
}

impl Sandbox {
    pub fn spawn(executor: &BackgroundExecutor, code: String, init: String, deadline: Instant) -> Self {
        let execution = Arc::new(Execution { deadline, stopped: AtomicBool::new(false) });
        let (batch_tx, batches) = async_channel::bounded(1);
        let (replies, reply_rx) = async_channel::bounded::<Reply>(CONCURRENT_CALLS);
        let worker = executor.spawn({
            let execution = execution.clone();
            async move {
                let _slot = SANDBOX_SLOTS.acquire().await;
                let result = async {
                    ensure!(!execution.interrupted(), "Code Mode interrupted");
                    let mut vm = Vm::new(execution)?;
                    let handler = vm.eval(PRELUDE)?;
                    let script = vm.eval_script(&code)?;
                    let input = vm.string(&init)?;
                    let value = vm.call(handler, &[input, script])?;
                    vm.free_value(value)?;
                    vm.free_value(input)?;
                    vm.free_value(script)?;
                    let mut handled_reply = false;
                    loop {
                        vm.drain()?;
                        let value = vm.call(handler, &[])?;
                        let mut batch: Batch = serde_json::from_str(&vm.read_string(value, MAX_MESSAGE_BYTES)?)
                            .context("Invalid Code Mode sandbox message")?;
                        vm.free_value(value)?;
                        batch.handled_reply = handled_reply;
                        let finished = batch.done.is_some() || !batch.waiting;
                        if batch_tx.send(Ok(batch)).await.is_err() || finished {
                            break;
                        }
                        let Ok(reply) = reply_rx.recv().await else { break };
                        let id = reply.id;
                        let message = match reply.result {
                            Ok(value) => serde_json::json!({ "id": id, "value": value }),
                            Err(error) => serde_json::json!({ "id": id, "error": error }),
                        };
                        let input = vm.string(&serde_json::to_string(&message)?)?;
                        let value = vm.call(handler, &[input])?;
                        vm.free_value(value)?;
                        vm.free_value(input)?;
                        handled_reply = true;
                    }
                    Ok(())
                }.await;
                if let Err(error) = result {
                    if batch_tx.send(Err(error)).await.is_err() {
                        return;
                    }
                }
            }
        });
        Self { batches, replies, execution, _worker: worker }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.execution.stopped.store(true, Ordering::Relaxed);
        if let Some(Ok(module)) = MODULE.get() {
            module.engine().increment_epoch();
        }
        self.replies.close();
        self.batches.close();
    }
}

struct State {
    execution: Arc<Execution>,
    limits: StoreLimits,
}

struct Vm {
    store: Store<State>,
    instance: Instance,
    memory: Memory,
    undefined: i32,
}

impl Vm {
    fn new(execution: Arc<Execution>) -> Result<Self> {
        let module = MODULE.get_or_init(|| {
            let mut config = Config::new();
            config.epoch_interruption(true);
            Engine::new(&config)
                .and_then(|engine| Module::new(&engine, WASM))
                .map_err(|error| error.to_string())
        }).as_ref().map_err(|error| anyhow!("Could not load QuickJS: {error}"))?;
        ensure!(!execution.interrupted(), "Code Mode interrupted");
        let engine = module.engine();
        let mut linker = Linker::<State>::new(engine);
        linker
            .func_wrap("env", "host_get_timezone_offset", |_: i32, _: i32| 0_i32)
            .map_err(wasm_error)?;
        linker.func_wrap("env", "host_interrupt", |caller: Caller<'_, State>| {
            i32::from(caller.data().execution.interrupted())
        }).map_err(wasm_error)?;
        linker.func_wrap("wasi_snapshot_preview1", "clock_time_get", |mut caller: Caller<'_, State>, clock: i32, _: i64, ptr: u32| -> i32 {
            let nanos = match clock {
                0 => SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(),
                1 => monotonic_nanos(),
                _ => return 28, // EINVAL
            };
            let Some(memory) = caller.get_export("memory").and_then(|export| export.into_memory()) else { return 21 };
            match memory.write(caller, ptr as usize, &(nanos as u64).to_le_bytes()) {
                Ok(()) => 0,
                Err(_) => 21, // EFAULT
            }
        }).map_err(wasm_error)?;
        linker.func_wrap("wasi_snapshot_preview1", "random_get", |mut caller: Caller<'_, State>, ptr: u32, size: u32| -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(|export| export.into_memory()) else { return 21 };
            if size > 4096 { return 28; }
            let Some(range) = memory.data_mut(caller).get_mut(ptr as usize..ptr.saturating_add(size) as usize) else { return 21 };
            rand::rng().fill_bytes(range);
            0
        }).map_err(wasm_error)?;
        // The reactor imports optional callbacks and libc I/O. None get ambient host access.
        linker.define_unknown_imports_as_traps(module).map_err(wasm_error)?;
        let mut store = Store::new(engine, State {
            execution,
            limits: StoreLimitsBuilder::new().memory_size(64 * 1024 * 1024).instances(1).build(),
        });
        store.limiter(|state| &mut state.limits);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|context| {
            if context.data().execution.interrupted() {
                Ok(UpdateDeadline::Interrupt)
            } else {
                Ok(UpdateDeadline::Continue(1))
            }
        });
        ensure!(!store.data().execution.interrupted(), "Code Mode interrupted");
        let instance = linker.instantiate(&mut store, module).map_err(wasm_error)?;
        let memory = instance.get_memory(&mut store, "memory").context("QuickJS has no memory export")?;
        let mut vm = Self { store, instance, memory, undefined: 0 };
        vm.invoke::<_, ()>("_initialize", ())?;
        ensure!(vm.invoke::<_, i32>("qjs_init", ())? == 0, "Could not initialize QuickJS");
        vm.invoke::<_, ()>("qjs_set_memory_limit", HEAP_BYTES)?;
        vm.invoke::<_, ()>("qjs_set_max_stack_size", 512 * 1024_i32)?;
        vm.invoke::<_, ()>("qjs_set_interrupt_handler", 1_i32)?;
        vm.undefined = vm.invoke("qjs_get_undefined", ())?;
        ensure!(vm.undefined != 0, "Could not initialize QuickJS values");
        Ok(vm)
    }

    fn invoke<P: WasmParams, R: WasmResults>(&mut self, name: &str, params: P) -> Result<R> {
        let function = self.instance.get_typed_func::<P, R>(&mut self.store, name)
            .map_err(wasm_error)?;
        function.call(&mut self.store, params).map_err(wasm_error)
    }

    fn alloc(&mut self, bytes: &[u8]) -> Result<i32> {
        ensure!(bytes.len() <= MAX_MESSAGE_BYTES, "Code Mode message is too large");
        let ptr: i32 = self.invoke("wasm_malloc", bytes.len() as i32 + 1)?;
        ensure!(ptr > 0, "QuickJS allocation failed");
        self.memory.write(&mut self.store, ptr as usize, bytes).map_err(wasm_error)?;
        self.memory.write(&mut self.store, ptr as usize + bytes.len(), &[0]).map_err(wasm_error)?;
        Ok(ptr)
    }

    fn eval_script(&mut self, code: &str) -> Result<i32> {
        // The inner block lets a script shadow helpers with local names such as `text`.
        self.eval(&format!(concat!(
            "(async function(tools, ALL_TOOLS, searchTools, describeTool, describeNamespace, ",
            "text, console, store, load) {{\n\"use strict\";\n{{\n{}\n}}\n}})",
        ), code))
    }

    fn eval(&mut self, script: &str) -> Result<i32> {
        let ptr = self.alloc(script.as_bytes())?;
        let filename = self.alloc(b"codemode.js")?;
        let value = self.invoke("qjs_eval", (ptr, script.len() as i32, filename, 0_i32))?;
        self.invoke::<_, ()>("wasm_free", ptr)?;
        self.invoke::<_, ()>("wasm_free", filename)?;
        self.check_value(value)
    }

    fn string(&mut self, message: &str) -> Result<i32> {
        let ptr = self.alloc(message.as_bytes())?;
        let value = self.invoke("qjs_new_string", (ptr, message.len() as i32))?;
        self.invoke::<_, ()>("wasm_free", ptr)?;
        self.check_value(value)
    }

    fn call(&mut self, function: i32, args: &[i32]) -> Result<i32> {
        let bytes: Vec<u8> = args.iter().flat_map(|arg| arg.to_le_bytes()).collect();
        let ptr = if args.is_empty() { 0 } else { self.alloc(&bytes)? };
        let value = self.invoke("qjs_call", (function, self.undefined, args.len() as i32, ptr))?;
        if ptr != 0 {
            self.invoke::<_, ()>("wasm_free", ptr)?;
        }
        self.check_value(value)
    }

    fn check_value(&mut self, value: i32) -> Result<i32> {
        ensure!(value != 0, "QuickJS allocation failed");
        if self.invoke::<_, i32>("qjs_is_exception", value)? != 0 {
            let exception = self.invoke("qjs_get_exception", ())?;
            ensure!(exception != 0, "QuickJS exception could not be read");
            return Err(anyhow!("{}", self.read_string(exception, 8192)?));
        }
        Ok(value)
    }

    fn free_value(&mut self, value: i32) -> Result<()> {
        self.invoke("qjs_free_value", value)
    }

    fn read_string(&mut self, value: i32, limit: usize) -> Result<String> {
        let ptr: i32 = self.invoke("qjs_get_string", value)?;
        ensure!(ptr > 0, "Could not read QuickJS string");
        let bytes = self.memory.data(&self.store).get(ptr as usize..).context("Invalid QuickJS string pointer")?;
        let len = bytes.iter().take(limit + 1).position(|byte| *byte == 0).context("QuickJS string exceeds its limit")?;
        let text = String::from_utf8_lossy(&bytes[..len]).into_owned();
        self.invoke::<_, ()>("qjs_free_cstring", ptr)?;
        Ok(text)
    }

    fn drain(&mut self) -> Result<()> {
        while self.invoke::<_, i32>("qjs_is_job_pending", ())? != 0 {
            ensure!(!self.store.data().execution.interrupted(), "Code Mode interrupted");
            ensure!(self.invoke::<_, i32>("qjs_execute_pending_job", ())? >= 0, "QuickJS promise job failed");
        }
        Ok(())
    }
}

fn wasm_error(error: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{error:#}")
}

fn monotonic_nanos() -> u128 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn vm() -> Vm {
        Vm::new(Arc::new(Execution {
            deadline: Instant::now() + Duration::from_secs(60),
            stopped: AtomicBool::new(false),
        })).expect("instantiate the vendored QuickJS reactor")
    }

    fn finish_script(vm: &mut Vm, script: &str, output_bytes: usize) -> Batch {
        let prelude = vm.eval(PRELUDE).unwrap();
        let script = vm.eval_script(script).unwrap();
        let args = serde_json::json!({"store": {}, "catalog": [], "output_bytes": output_bytes});
        let args = vm.string(&args.to_string()).unwrap();
        vm.call(prelude, &[args, script]).unwrap();
        vm.drain().unwrap();
        let value = vm.call(prelude, &[]).unwrap();
        serde_json::from_str(&vm.read_string(value, MAX_MESSAGE_BYTES).unwrap()).unwrap()
    }

    #[test]
    fn codemode_quickjs_has_no_ambient_host_access() {
        let batch = finish_script(&mut vm(), r#"
            let count = 0;
            for (let i = 0; i < 3; i++) count += i;
            const text = await Promise.resolve(count);
            return [typeof process, typeof fetch, typeof require, typeof setTimeout, text];
        "#, 1024);
        assert_eq!(batch.output, [r#"["undefined","undefined","undefined","undefined",3]"#]);
        assert!(batch.done.unwrap().error.is_none());
    }

    #[test]
    fn codemode_truncates_output_and_errors_at_unicode_boundaries() {
        let batch = finish_script(
            &mut vm(),
            "store('cursor', 3); text('abc😀'); text('x');",
            4,
        );
        assert_eq!(batch.output, ["abc"]);
        assert!(batch.truncated);
        let done = batch.done.expect("script finished");
        assert!(done.error.is_none());
        let mut store = std::collections::BTreeMap::new();
        done.writes
            .expect("script returned its store changes")
            .apply(&mut store);
        assert_eq!(store.get("cursor"), Some(&Value::from(3)));

        let batch = finish_script(&mut vm(), "throw 'a'.repeat(2047) + '😀';", 4);
        assert_eq!(
            batch.done.expect("script failed").error,
            Some("a".repeat(2047))
        );
    }

    #[test]
    fn codemode_interrupts_busy_loops_and_promise_jobs() {
        for (source, pending_jobs) in [
            ("while (true) {}", false),
            ("const again = () => Promise.resolve().then(again); again();", true),
        ] {
            let mut vm = vm();
            vm.store.data_mut().execution = Arc::new(Execution {
                deadline: Instant::now() + Duration::from_millis(40),
                stopped: AtomicBool::new(false),
            });
            let engine = vm.store.engine().clone();
            let execution = vm.store.data().execution.clone();
            let interrupt = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(40));
                execution.stopped.store(true, Ordering::Relaxed);
                engine.increment_epoch();
            });
            let result = vm.eval(source).and_then(|_| if pending_jobs { vm.drain() } else { Ok(()) });
            interrupt.join().unwrap();
            assert!(result.is_err());
        }
        assert_eq!(finish_script(&mut vm(), "return 42;", 1024).output, ["42"]);
    }
}
