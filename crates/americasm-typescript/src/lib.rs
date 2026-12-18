//! Compiles TypeScript (`.ts`, `.tsx`) resource scripts to Lua.
//!
//! The TypeScript compiler and TypeScriptToLua are packed into `compiler.js.gz` (see `bundle/`)
//! and run in an embedded JavaScript engine, so neither the server owner nor the script author
//! installs Node.js or any package. The engine sees only the text handed to it: no files, no
//! network.

mod editor;
mod resource;
mod types;

pub use editor::{types_dir, write_editor_files};
pub use resource::{Report, ResourceCompiler};

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const COMPILER: &[u8] = include_bytes!("../compiler.js.gz");

/// The type checker recurses deeply on ordinary code.
const THREAD_STACK: usize = 64 << 20;
const ENGINE_STACK: usize = 48 << 20;
/// A single compile that takes longer than this is stopped.
const COMPILE_TIMEOUT: Duration = Duration::from_secs(60);
/// The loaded compiler holds about 110 MB, so it is dropped when nothing needed it for this long.
const IDLE: Duration = Duration::from_secs(60);

/// One script to compile. Paths are relative to the resource folder, with `/`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Input {
    /// Text of every file an import may reach, and of the resource's own `.d.ts` files.
    pub files: BTreeMap<String, String>,
    /// The game's type files, by name.
    pub types: BTreeMap<String, String>,
    /// The script to compile: a key of `files`.
    pub entry: String,
    /// TypeScript's `strict` option.
    pub strict: bool,
    /// Report type errors (as warnings). Syntax errors are always reported.
    pub check: bool,
    /// The function JSX elements call.
    #[serde(rename = "jsxFactory")]
    pub jsx_factory: String,
    /// Files this script must not import, such as server files from a client script.
    pub blocked: Vec<String>,
    /// The resource's other scripts on the same side: keys of `files`. Their globals are known
    /// here; their code is not part of the Lua.
    pub visible: Vec<String>,
    /// Scripts with the same scope load an imported file once and share it: the resource's name.
    pub scope: String,
    /// The resource has several TypeScript scripts, so any of them may be the one that loads the
    /// language library for all: give each the whole library instead of the parts it uses.
    #[serde(rename = "wholeLibrary")]
    pub whole_library: bool,
}

/// How bad a [`Diagnostic`] is.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// There is no Lua.
    Error,
    /// The Lua was written anyway.
    Warning,
}

/// One problem the compiler found.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub level: Level,
    /// Relative to the resource folder; empty when no file is to blame.
    pub file: String,
    /// From 1; 0 when unknown.
    pub line: u32,
    /// From 1; 0 when unknown.
    pub column: u32,
    /// TypeScript's number for this error (`TS2304`), or 0.
    pub code: u32,
    pub text: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.file.is_empty() {
            f.write_str(&self.file)?;
            if self.line > 0 {
                write!(f, ":{}:{}", self.line, self.column)?;
            }
            f.write_str(": ")?;
        }
        f.write_str(&self.text)?;
        if self.code > 0 {
            write!(f, " (TS{})", self.code)?;
        }
        Ok(())
    }
}

/// An imported file inside the generated Lua.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Module {
    pub file: String,
    /// The Lua line that holds the file's line 1.
    #[serde(rename = "firstLine")]
    pub first_line: u32,
}

/// What [`Compiler::compile`] returns.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Output {
    /// Empty when there is an error. A line here is the same line of the script.
    pub lua: String,
    pub modules: Vec<Module>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Output {
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.level == Level::Error)
    }
}

type Job = (String, mpsc::Sender<Result<String, String>>);

#[derive(Default)]
struct WorkerState {
    next_generation: u64,
    current: Option<(u64, mpsc::Sender<Job>)>,
}

/// The compiler, on its own thread. Loading it takes about half a second, so keep one while
/// several scripts compile; it unloads itself when idle and loads again when needed.
#[derive(Default)]
pub struct Compiler {
    jobs: std::sync::Arc<std::sync::Mutex<WorkerState>>,
}

impl Compiler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Compiles one script. `Err` means the compiler itself failed, not the script.
    pub fn compile(&self, input: &Input) -> Result<Output, String> {
        let json = serde_json::to_string(input).map_err(|e| e.to_string())?;
        let reply = self
            .send(json)?
            .recv()
            .map_err(|_| "the TypeScript compiler stopped".to_owned())??;
        serde_json::from_str(&reply).map_err(|e| format!("TypeScript compiler answer: {e}"))
    }

    fn send(&self, json: String) -> Result<mpsc::Receiver<Result<String, String>>, String> {
        self.send_with_idle(json, IDLE)
    }

    fn send_with_idle(
        &self,
        json: String,
        idle: Duration,
    ) -> Result<mpsc::Receiver<Result<String, String>>, String> {
        let mut state = self.jobs.lock().unwrap_or_else(|e| e.into_inner());

        let (reply, answer) = mpsc::channel();
        let mut job = (json, reply);

        if let Some((_, tx)) = state.current.as_ref() {
            match tx.send(job) {
                Ok(()) => return Ok(answer),
                Err(mpsc::SendError(back)) => job = back,
            }
        }

        let generation = state.next_generation;
        state.next_generation = state.next_generation.wrapping_add(1);

        let (tx, rx) = mpsc::channel();
        let shared = std::sync::Arc::downgrade(&self.jobs);

        std::thread::Builder::new()
            .name("typescript".to_owned())
            .stack_size(THREAD_STACK)
            .spawn(move || serve(rx, shared, generation, idle))
            .map_err(|e| format!("TypeScript compiler thread: {e}"))?;

        tx.send(job)
            .map_err(|_| "the TypeScript compiler did not start".to_owned())?;

        state.current = Some((generation, tx));

        Ok(answer)
    }
}
fn serve(
    jobs: mpsc::Receiver<Job>,
    shared: std::sync::Weak<std::sync::Mutex<WorkerState>>,
    generation: u64,
    idle: Duration,
) {
    let Ok(first) = jobs.recv() else {
        return;
    };

    let mut engine = Engine::load();
    let mut next = Some(first);

    while let Some((json, reply)) = next {
        let result = match &engine {
            Ok(e) => e.compile(json),
            Err(why) => Err(why.clone()),
        };

        if result.is_err() {
            engine = Engine::load();
        }

        let _ = reply.send(result);

        next = match jobs.recv_timeout(idle) {
            Ok(job) => Some(job),

            Err(mpsc::RecvTimeoutError::Timeout) => receive_after_idle(&jobs, &shared, generation),

            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(shared) = shared.upgrade() {
                    let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());

                    if state
                        .current
                        .as_ref()
                        .is_some_and(|(id, _)| *id == generation)
                    {
                        state.current = None;
                    }
                }

                None
            }
        };
    }
}

struct Engine {
    context: rquickjs::Context,
    _runtime: rquickjs::Runtime,
    deadline: std::sync::Arc<std::sync::Mutex<Option<Instant>>>,
}

impl Engine {
    fn load() -> Result<Self, String> {
        let fail = |e: &dyn fmt::Display| format!("TypeScript compiler: {e}");
        let mut source = String::new();
        flate2::read::GzDecoder::new(COMPILER)
            .read_to_string(&mut source)
            .map_err(|e| fail(&e))?;
        let runtime = rquickjs::Runtime::new().map_err(|e| fail(&e))?;
        runtime.set_max_stack_size(ENGINE_STACK);
        runtime.set_memory_limit(1 << 30);
        let context = rquickjs::Context::full(&runtime).map_err(|e| fail(&e))?;
        context.with(|c| c.eval::<(), _>(source).map_err(|e| js_error(&c, &e)))?;
        let deadline = std::sync::Arc::new(std::sync::Mutex::new(None::<Instant>));
        let limit = deadline.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            let at = *limit.lock().unwrap_or_else(|e| e.into_inner());
            at.is_some_and(|at| Instant::now() > at)
        })));
        Ok(Self {
            context,
            _runtime: runtime,
            deadline,
        })
    }

    fn set_deadline(&self, at: Option<Instant>) {
        *self.deadline.lock().unwrap_or_else(|e| e.into_inner()) = at;
    }

    fn compile(&self, json: String) -> Result<String, String> {
        self.set_deadline(Some(Instant::now() + COMPILE_TIMEOUT));
        let result = self.context.with(|c| {
            let compile: rquickjs::Function =
                c.globals().get("compile").map_err(|e| js_error(&c, &e))?;
            compile
                .call::<_, String>((json,))
                .map_err(|e| js_error(&c, &e))
        });
        self.set_deadline(None);
        result
    }
}

fn js_error(c: &rquickjs::Ctx<'_>, e: &rquickjs::Error) -> String {
    let thrown = c.catch();
    let message = thrown
        .as_exception()
        .and_then(|x| x.message())
        .unwrap_or_else(|| e.to_string());
    format!("TypeScript compiler: {message}")
}

/// Changes whenever a different compiler is built in, so cached Lua is not reused across it.
pub fn compiler_fingerprint() -> String {
    blake3::hash(COMPILER).to_hex().to_string()
}

fn receive_after_idle(
    jobs: &mpsc::Receiver<Job>,
    shared: &std::sync::Weak<std::sync::Mutex<WorkerState>>,
    generation: u64,
) -> Option<Job> {
    let shared = shared.upgrade()?;
    let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());

    if !state
        .current
        .as_ref()
        .is_some_and(|(id, _)| *id == generation)
    {
        return None;
    }

    match jobs.try_recv() {
        Ok(job) => Some(job),

        Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected) => {
            state.current = None;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typescript_huge_instantiation_returns_a_heap_error() {
        std::thread::Builder::new()
            .stack_size(THREAD_STACK)
            .spawn(|| {
                let compile = |engine: &Engine, source: &str| {
                    let input = Input {
                        files: BTreeMap::from([("main.ts".to_owned(), source.to_owned())]),
                        entry: "main.ts".to_owned(),
                        check: true,
                        ..Input::default()
                    };
                    engine.compile(serde_json::to_string(&input).unwrap())
                };
                let huge = r#"type Tuple<N extends number, T extends number[] = []> =
                                  T["length"] extends N ? T : Tuple<N, [...T, 0]>;
                              type Huge = Tuple<900>;
                              const count: Huge["length"] = 900;"#;
                let engine = Engine::load().unwrap();
                assert_eq!(engine._runtime.memory_usage().malloc_limit, 1 << 30);
                let output: Output = serde_json::from_str(&compile(&engine, huge).unwrap()).unwrap();
                assert!(output.errors().next().is_none(), "{:?}", output.diagnostics);
                drop(engine);

                // Warm the library in a fresh engine. Reduce headroom so the same type hits
                // the allocator limit without requiring a gigabyte on every test run.
                let engine = Engine::load().unwrap();
                let runtime = &engine._runtime;
                compile(&engine, "const value = 1;").unwrap();
                runtime.run_gc();
                let used = usize::try_from(runtime.memory_usage().malloc_size).unwrap();
                runtime.set_memory_limit(used + (16 << 20));
                compile(&engine, "const value = 2;").unwrap();
                // QuickJS throws null if even the error object cannot be allocated.
                let error = compile(&engine, huge).unwrap_err();
                assert!(
                    error.contains("out of memory")
                        || error == "TypeScript compiler: Exception generated by QuickJS",
                    "{error}"
                );
            })
            .unwrap()
            .join()
            .unwrap();
}

}
