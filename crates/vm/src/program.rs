//! Running a program: the command line, the interpreter flags, `__main__`, and uncaught exceptions.
//!
//! The command line is `x2 [option] ... [-c cmd | -m mod | file | -] [arg] ...`; programs
//! run and report uncaught exceptions as CPython does (`corpus/README.md`, "How programs are
//! run").
//!
//! - [`parse_command_line`] is CPython 3.14's option parser (`Python/getopt.c`,
//!   `Python/initconfig.c`) for the options x2 implements, plus x2's own long options; it
//!   reads the `PYTHON*` environment (unless `-E`/`-I`) and produces an [`Invocation`]: the
//!   [`Target`], `sys.argv`, `sys.path`, the [`VmConfig`], the [`Flags`], the `-X` options and
//!   the warning options. [`configure`] publishes the flags on a new interpreter before the
//!   builtins are installed ([`flags`], [`xoptions`]: `sys.flags`, `sys._xoptions`, the
//!   standard streams and the compiler read them) and locates the installation ([`locate`]:
//!   `sys.executable`, virtual environments).
//! - A configured [`run`] first does CPython's start-up: `faulthandler`, the installation's
//!   `sys` paths, `import site` (unless `-S`), then `sys.path[0]` (a JS main's last two wait for
//!   its first Python import: [`ensure_site`]); then the banner, the target,
//!   and interactive mode (`-i`, or stdin on a terminal without a target): `PYTHONSTARTUP`,
//!   `sys.__interactivehook__`, the stdlib's `_pyrepl` on a terminal, else [`base_repl`].
//! - [`crate::source::compile_file`] decodes through the runtime codec registry, parses,
//!   analyzes and compiles (the compiler verifies every code unit in debug builds). A
//!   rejected source becomes a Python exception and follows the same uncaught-exception
//!   path, including `sys.excepthook`, as an exception raised by the module body.
//! - `__main__` is a new module whose namespace holds, in CPython's order, `__name__`,
//!   `__doc__`, `__package__`, `__loader__`, `__spec__` (`None` but the name and the loader),
//!   `__builtins__` (the `builtins` module) and, for a file or stdin, `__file__` (CPython
//!   3.15 no longer sets `__cached__`); it is entered in `sys.modules` when that exists.
//!   `__loader__` is `SourceFileLoader('__main__', file)` for source scripts,
//!   `SourcelessFileLoader('__main__', file)` for bytecode scripts and `BuiltinImporter`
//!   otherwise. Its code runs as a function over that namespace ([`call::run_with_locals`]).
//!   - A source script runs from its file ([`main_path`]); `-x` blanks its first line.
//!   - A bytecode script loads its verified x2 code directly, with the optimization
//!     applied when it was written and the metadata of a `__main__` script.
//!   - `-c cmd` compiles `cmd` as `<string>` and registers it with `linecache` (CPython's
//!     `linecache._register_code`), so tracebacks show its lines.
//!   - `-` (or no target) reads the program from stdin as the file `<stdin>`.
//!   - `-m mod` calls `runpy._run_module_as_main(mod, True)` with `__main__` in place.
//! - An uncaught `SystemExit` exits with its code: `None` → 0, an int → that int (the OS keeps
//!   the low 8 bits), anything else → printed to stderr, status 1. Any other uncaught
//!   exception is CPython's `_PyErr_PrintEx`: `sys.last_exc`, `last_type`, `last_value` and
//!   `last_traceback` are set on the canonical `sys` module, then `sys.excepthook(type,
//!   value, traceback)` reports it (its default prints [`traceback::format_exception`] to
//!   stderr), status 1.
//!   An unreadable file reports `can't open file` with status 2.
//! - The script path (`__file__`, the `can't open file` message and the source compiler's
//!   filename) is [`main_path`], CPython 3.9+'s absolute form. Bytecode keeps the filename
//!   it was compiled with.

use std::borrow::Cow;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use abi::Value;
use compiler::CodeUnit;
use frontend::lex::SourceKind;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Rt, attribute, intern, mro, number, repr, string,
};

use crate::state::{Baseline, Driver, Quicken, Record, VmConfig, VmThread};
use crate::{StateKey, call, function, import, module, source, traceback};

/// `sys.version` and the text after `Python ` that `-VV` prints.
pub const VERSION: &str = "3.15.2 (x2) [Rust]";

/// The interpreter flags a command line selects (CPython's `PyConfig` fields behind
/// `sys.flags`, plus the stream and source options).
///
/// The default is CPython 3.15's default configuration: every option off but UTF-8 mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags {
    /// `-d`, `PYTHONDEBUG`: `sys.flags.debug` (no other effect, as on release builds).
    pub debug: bool,
    /// `-O` count, `PYTHONOPTIMIZE`: 1 drops `assert` and makes `__debug__` false; 2 also
    /// drops docstrings.
    pub optimize: u8,
    /// `-B`, `PYTHONDONTWRITEBYTECODE`: reported in `sys.flags` (x2 never writes bytecode).
    pub dont_write_bytecode: bool,
    /// `-s`, `PYTHONNOUSERSITE` (implied by `-I`).
    pub no_user_site: bool,
    /// `-S`.
    pub no_site: bool,
    /// `-E` (implied by `-I`): the `PYTHON*` variables are ignored.
    pub ignore_environment: bool,
    /// `-q`.
    pub quiet: bool,
    /// `-I`.
    pub isolated: bool,
    /// `-X dev`, `PYTHONDEVMODE`: adds the `default` warning filter.
    pub dev_mode: bool,
    /// UTF-8 mode: on unless `-X utf8=0` or `PYTHONUTF8=0` (PEP 686, CPython 3.15).
    pub utf8_mode: bool,
    /// `-X lazy_imports=all`, `PYTHON_LAZY_IMPORTS=all`: every eligible import is lazy
    /// (`sys.flags.lazy_imports` is 1, else -1; `sys.get_lazy_imports()` starts at `'all'`).
    pub lazy_imports: bool,
    /// `-X warn_default_encoding`, `PYTHONWARNDEFAULTENCODING`.
    pub warn_default_encoding: bool,
    /// `-P`, `PYTHONSAFEPATH` (implied by `-I`): no script, module or current directory is
    /// prepended to `sys.path`.
    pub safe_path: bool,
    /// `-u`, `PYTHONUNBUFFERED`: the binary layers of stdout and stderr are unbuffered.
    pub unbuffered: bool,
    /// `-x`: the script's first line is skipped (line numbers are kept).
    pub skip_first_line: bool,
    /// `-i`, `PYTHONINSPECT`: enter the interactive loop after the script, `-c` or `-m`.
    pub inspect: bool,
    /// `-i`: stdin counts as interactive even when it is not a terminal.
    pub interactive: bool,
    /// `-X faulthandler`, `PYTHONFAULTHANDLER`: `faulthandler.enable()` at start-up.
    pub fault_handler: bool,
    /// `-v` count, `PYTHONVERBOSE`: import tracing messages on stderr (level 1).
    pub verbose: u8,
    /// `-X importtime[=2]`, `PYTHONPROFILEIMPORTTIME`: import timings on stderr; 2 also logs
    /// imports of modules already loaded.
    pub import_time: u8,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            debug: false,
            optimize: 0,
            dont_write_bytecode: false,
            no_user_site: false,
            no_site: false,
            ignore_environment: false,
            quiet: false,
            isolated: false,
            dev_mode: false,
            utf8_mode: true,
            lazy_imports: false,
            warn_default_encoding: false,
            safe_path: false,
            unbuffered: false,
            skip_first_line: false,
            inspect: false,
            interactive: false,
            fault_handler: false,
            verbose: 0,
            import_time: 0,
        }
    }
}

/// What the interpreter runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A script file, as given on the command line.
    Script(String),
    /// `-m mod`.
    Module(String),
    /// `-c cmd`.
    Command(String),
    /// `-` or no target: the program is read from stdin.
    Stdin,
    /// A JavaScript module given as text, run as the main program under `filename` (Bun's
    /// front end: `-e`/`-p`, and `test`, which runs the bundled test runner). `sys.argv`
    /// starts with `-c`, so `process.argv` is `[execPath, ...arguments]` as in Bun.
    JsSource {
        /// The file name the module runs as; relative imports resolve against its directory.
        filename: String,
        /// The module's source text.
        source: String,
    },
}

/// Profile files to write on program exit, and the instructions to single-step. Both CPU
/// formats can share a capture; Markdown takes precedence when both heap formats are requested.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileOptions {
    /// `--cpu-prof`: a Chrome DevTools CPU profile.
    pub cpu: bool,
    /// `--cpu-prof-md`: a Markdown CPU profile.
    pub cpu_md: bool,
    /// `--heap-prof`: a V8 heap snapshot.
    pub heap: bool,
    /// `--heap-prof-md`: a Markdown heap profile.
    pub heap_md: bool,
    /// `--steps=N`: the main thread's instructions to single-step (0: none); the `x2` command
    /// writes them into `Steps.PID.json` and exits.
    pub steps: u32,
    /// `--steps-after=SECONDS`: how long the program runs before stepping (the `x2` command
    /// waits one second without it).
    pub steps_after: Option<Duration>,
}

impl ProfileOptions {
    /// Records `arg` when it is one of the options with a valid value; whether it was.
    fn take(&mut self, arg: &str) -> bool {
        match arg {
            "--cpu-prof" => self.cpu = true,
            "--cpu-prof-md" => self.cpu_md = true,
            "--heap-prof" => self.heap = true,
            "--heap-prof-md" => self.heap_md = true,
            _ => {
                if let Some(count) = arg.strip_prefix("--steps=") {
                    match count.parse() {
                        Ok(count) if count > 0 => self.steps = count,
                        _ => return false,
                    }
                } else if let Some(seconds) = arg.strip_prefix("--steps-after=") {
                    match seconds.parse().map(Duration::try_from_secs_f64) {
                        Ok(Ok(after)) => self.steps_after = Some(after),
                        _ => return false,
                    }
                } else {
                    return false;
                }
            }
        }
        true
    }

    /// Whether any profile file is to be written at exit.
    pub const fn writes_files(&self) -> bool {
        self.cpu || self.cpu_md || self.heap || self.heap_md
    }
}

/// Everything a command line decides before the interpreter starts.
#[derive(Clone, Debug)]
pub struct Invocation {
    /// What runs.
    pub target: Target,
    /// `sys.argv`.
    pub argv: Vec<String>,
    /// `sys.path` while `site` is imported: `PYTHONPATH` (absolute), the standard library.
    pub path: Vec<String>,
    /// The entry put in front of `sys.path` after `site` ran: the script's directory, the
    /// current directory for `-m`, `''` for `-c` and stdin; `None` with `-P`/`-I`.
    pub path0: Option<String>,
    /// The interpreter-thread settings (x2's own options and `PYTHONHASHSEED`).
    pub config: VmConfig,
    /// The interpreter flags.
    pub flags: Flags,
    /// `-X` options in order, `None` for a bare `-X name` (`sys._xoptions`).
    pub xoptions: Vec<(String, Option<String>)>,
    /// `-b` count.
    pub bytes_warning: u8,
    /// `sys.warnoptions` before the bytes-warning filter: the dev-mode filter,
    /// `PYTHONWARNINGS`, then `-W`, each kept at its first occurrence.
    pub warnoptions: Vec<String>,
    /// `-X int_max_str_digits=N` or `PYTHONINTMAXSTRDIGITS`.
    pub int_max_str_digits: Option<usize>,
    /// The CPU count from `-X cpu_count` or `PYTHON_CPU_COUNT`, or `-1` for the default.
    pub cpu_count: i32,
    /// `--record=FILE`: the trace-record file ([`VmThread::set_record_file`]).
    pub record_file: Option<String>,
    /// `-X tracemalloc[=N]`, `PYTHONTRACEMALLOC=N`: frames `_tracemalloc.start` keeps; 0
    /// does not trace.
    pub tracemalloc: u32,
    /// File profiles requested for this invocation.
    pub profiles: ProfileOptions,
    /// Bun's `--no-addons`: `process.dlopen` and `require` of `.node` addons are refused.
    pub no_addons: bool,
    /// Expose `stream/iter` and `zlib/iter` for this process and its workers.
    pub experimental_stream_iter: bool,
    /// `-X x2_leaves=off` or `X2_LEAVES=off`: the `_x2_*` leaf accelerators of the owned
    /// library modules refuse to import, so those modules run their Python reference code
    /// (`docs/contracts/builtins.md`, "Leaf accelerators").
    pub leaves_off: bool,
    /// `-X native_stdlib` or `X2_NATIVE_STDLIB`: which native library modules run in place of
    /// their upstream source (ADR 0217, [`import::set_native_stdlib`]).
    pub native_stdlib: import::NativeStdlib,
    /// The current directory when the command line was read (`None` when it cannot be
    /// read): [`configure`] locates the installation against it rather than asking again.
    pub cwd: Option<PathBuf>,
}

/// The outcome of [`parse_command_line`].
#[derive(Clone, Debug)]
pub enum Command {
    /// Run a program.
    Run(Box<Invocation>),
    /// `-V` (1) or `-VV` (2): print [`version_text`] and exit 0.
    Version(u8),
    /// `-h`, `-?`, `--help`: print [`help_text`] and exit 0.
    Help,
    /// `--help-env`, `--help-xoptions`, `--help-all`: print this text and exit 0.
    Print(String),
}

/// A command line the interpreter refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliError {
    /// A malformed command line: the message line, printed before [`usage_text`]; status 2.
    Usage(String),
    /// An invalid configuration value: the complete `Fatal Python error` text; status 1.
    Fatal(String),
}

/// The `usage:` and `Try` lines printed after a command-line error.
pub fn usage_text(program: &str) -> String {
    format!(
        "usage: {program} [option] ... [-c cmd | -m mod | file | -] [arg] ...\nTry `python -h' for more information.\n"
    )
}

/// The `-V` (`level` 1) or `-VV` text.
pub fn version_text(level: u8) -> String {
    if level >= 2 {
        format!("Python {VERSION}\n")
    } else {
        "Python 3.15.2\n".to_owned()
    }
}

/// The `-h` text: CPython's layout, listing the options x2 implements.
pub fn help_text(program: &str) -> String {
    format!(
        "usage: {program} [option] ... [-c cmd | -m mod | file | -] [arg] ...
Options (and corresponding environment variables):
-b     : issue warnings about converting bytes/bytearray to str and comparing
         bytes/bytearray with str or bytes with int. (-bb: issue errors)
         deprecated since 3.15 and will become no-op in 3.17.
-B     : don't write .pyc files on import (x2 never does); also PYTHONDONTWRITEBYTECODE=x
-c cmd : program passed in as string (terminates option list)
-d     : sets sys.flags.debug; also PYTHONDEBUG=x
-E     : ignore PYTHON* environment variables (such as PYTHONPATH)
-h     : print this help message and exit (also -? or --help)
-i     : inspect interactively after running script; forces a prompt even
         if stdin does not appear to be a terminal; also PYTHONINSPECT=x
-I     : isolate Python from the user's environment (implies -E, -P and -s)
-m mod : run library module as a script (terminates option list)
-O     : remove assert and __debug__-dependent statements; also PYTHONOPTIMIZE=x
-OO    : do -O changes and also discard docstrings
-P     : don't prepend a potentially unsafe path to sys.path; also
         PYTHONSAFEPATH
-q     : don't print version and copyright messages on interactive startup
-s     : don't add user site directory to sys.path; also PYTHONNOUSERSITE=x
-S     : don't imply 'import site' on initialization
-u     : force the stdout and stderr streams to be unbuffered;
         this option has no effect on stdin; also PYTHONUNBUFFERED=x
-v     : verbose (trace import statements); also PYTHONVERBOSE=x
-V     : print the Python version number and exit (also --version)
         when given twice, print more information about the build
-W arg : warning control; arg is action:message:category:module:lineno
         also PYTHONWARNINGS=arg
-x     : skip first line of source, allowing use of non-Unix forms of #!cmd
-X opt : set implementation-specific option
--help-env: print help about Python environment variables and exit
--help-xoptions: print help about implementation-specific -X options and exit
--help-all: print complete help information and exit

x2 options:
--driver=match|threaded : the bytecode driver
--no-quicken, --deopt-stress, --deopt-seed=N : quickening control
--gc-stress, --gc-verify, --gc-stats, --cache-stats, --step-reenter : diagnostics
--gc-at=N : collect once before heap allocation N (1-based), instead of normal GC pacing
--js-keep-dead-locals : keep JavaScript locals alive until their function returns
--thread-stress[=SEED] : hand the GIL over at every safepoint while threads exist
--hot-loop=N / --hot-func=N : loop back-edge / function-entry hot thresholds (defaults 1000 / 3000; tiered JS entry 12000)
--no-hot : hot counters never trip
--record[=FILE] : record one trace per hot loop to stderr or FILE (docs/contracts/jit.md)
--jit=on|off, --jit-stress : the tracing JIT (on by default; stress declines entries at random)
--jit-hotloop=N, --jit-maxmcode=MiB : JIT tuning
--jit-dump=ir,asm,bc,trace : listings to stdout (IR, annotated disassembly, bytecode), events to stderr
--jit-perf[=jitdump|map|vtune] : describe JIT code to samply/perf (/tmp/jit-PID.dump or /tmp/perf-PID.map)
    or VTune (the default when INTEL_JIT_PROFILER64 is set, as under VTune)
--cpu-prof / --cpu-prof-md : sample VM stacks; write DevTools JSON, Markdown, or both on exit
--heap-prof / --heap-prof-md : snapshot the live heap on exit (V8 JSON; Markdown takes precedence)
--steps=N, --steps-after=S : single-step the main thread's next N instructions after S seconds
    (default 1), write Steps.PID.json and exit (arm64 macOS or x86-64 Linux with glibc)
--baseline=off|on|always, --baseline-stress : the baseline template compiler (on by default)
--baseline-hotfunc=N, --baseline-maxmcode=MiB : baseline compile threshold and code limit
--dump=tokens|ast|ast-pos|sym|bc|live FILE : print a canonical dump of FILE
--parse-throughput FILE... : time decoding and parsing

Arguments:
file   : program read from script file
-      : program read from stdin (default; interactive mode if a tty)
arg ...: arguments passed to program in sys.argv[1:]
"
    )
}

/// `--help-xoptions`: CPython 3.15's text for the `-X` options x2 implements.
pub const HELP_XOPTIONS: &str = "The following implementation-specific options are available:
-X cpu_count=N: override the return value of os.cpu_count();
         -X cpu_count=default cancels overriding; also PYTHON_CPU_COUNT
-X dev : enable Python Development Mode; also PYTHONDEVMODE
-X disable-remote-debug: disable remote debugging; also PYTHON_DISABLE_REMOTE_DEBUG
-X faulthandler: dump the Python traceback on fatal errors;
         also PYTHONFAULTHANDLER
-X frozen_modules=[on|off]: accepted for compatibility; x2 loads the modules CPython
         freezes from the standard library either way
-X importtime[=2]: show how long each import takes; use -X importtime=2 to
         log imports of already-loaded modules; also PYTHONPROFILEIMPORTTIME
-X int_max_str_digits=N: limit the size of int<->str conversions;
         0 disables the limit; also PYTHONINTMAXSTRDIGITS
-X lazy_imports=[all|normal]: control global lazy imports;
         default is normal; also PYTHON_LAZY_IMPORTS
-X mp_start_method=[fork|spawn|forkserver]: the start method multiprocessing
         uses by default (x2 only); also X2_MP_START_METHOD
-X pathconfig_warnings=[0|1]: if true (1) then path configuration is allowed
         to log warnings into stderr; if false (0) suppress these warnings;
         set to true by default; also PYTHON_PATHCONFIG_WARNINGS
-X pycache_prefix=PATH: write code cache files to a parallel tree instead of to the
         code tree; also PYTHONPYCACHEPREFIX
-X tracemalloc[=N]: trace Python memory allocations; N sets a traceback limit
         of N frames (default: 1); also PYTHONTRACEMALLOC=N
-X utf8[=0|1]: enable (1) or disable (0) UTF-8 mode; also PYTHONUTF8
-X warn_default_encoding: enable opt-in EncodingWarning for 'encoding=None';
         also PYTHONWARNDEFAULTENCODING
-X x2_leaves=[on|off]: off makes the _x2_* accelerators of library modules
         refuse to import, so the modules run their Python code (x2 only);
         also X2_LEAVES
-X native_stdlib=[on|off|NAME,...]: off makes every standard-library module x2
         builds in Rust run its Python source instead; a list of module names does
         that for those modules (x2 only); also X2_NATIVE_STDLIB
";

/// `--help-env`: CPython 3.15's text for the environment variables x2 honours.
pub const HELP_ENV: &str = "Environment variables that change behavior:
PYTHONASYNCIODEBUG: enable asyncio debug mode
PYTHON_BASIC_REPL: use the traditional parser-based REPL
PYTHONBREAKPOINT: if this variable is set to 0, it disables the default
                  debugger.  It can be set to the callable of your debugger of
                  choice.
PYTHONHASHSEED  : if this variable is set to 'random', a random value is used
                  to seed the hashes of str and bytes objects.  It can also be
                  set to an integer in the range [0,4294967295] to get hash
                  values with a predictable seed.
PYTHONIOENCODING: encoding[:errors] used for stdin/stdout/stderr
PYTHONPATH      : ':'-separated list of directories prefixed to the
                  default module search path.  The result is sys.path.
PYTHONSTARTUP   : file executed on interactive startup (no default)
PYTHONUSERBASE  : defines the user base directory (site.USER_BASE)
X2_STDLIB      : the standard library directory x2 runs against
X2_CODE_CACHE  : 0 disables x2's code cache

These variables have equivalent command-line options (see --help for details):
PYTHON_CPU_COUNT: override the return value of os.cpu_count() (-X cpu_count)
PYTHONDEBUG     : enable parser debug mode (-d)
PYTHONDEVMODE   : enable Python Development Mode (-X dev)
PYTHONDONTWRITEBYTECODE: don't write code cache files (-B)
PYTHONFAULTHANDLER: dump the Python traceback on fatal errors (-X faulthandler)
PYTHONINSPECT   : inspect interactively after running script (-i)
PYTHONINTMAXSTRDIGITS: limit the size of int<->str conversions;
                  0 disables the limit (-X int_max_str_digits=N)
PYTHON_LAZY_IMPORTS: control global lazy imports (-X lazy_imports)
X2_MP_START_METHOD: the start method multiprocessing uses by default
                  (-X mp_start_method)
X2_LEAVES       : off makes library accelerators refuse to import
                  (-X x2_leaves)
X2_NATIVE_STDLIB: off, or module names, runs those library modules from their
                  Python source (-X native_stdlib)
PYTHONNOUSERSITE: disable user site directory (-s)
PYTHONOPTIMIZE  : enable level 1 optimizations (-O)
PYTHONPROFILEIMPORTTIME: show how long each import takes (-X importtime)
PYTHONPYCACHEPREFIX: root directory for code cache files
                  (-X pycache_prefix)
PYTHONSAFEPATH  : don't prepend a potentially unsafe path to sys.path.
PYTHONTRACEMALLOC: trace Python memory allocations (-X tracemalloc)
PYTHONUNBUFFERED: disable stdout/stderr buffering (-u)
PYTHONUTF8      : control the UTF-8 mode (-X utf8)
PYTHONVERBOSE   : trace import statements (-v)
PYTHONWARNDEFAULTENCODING: enable opt-in EncodingWarning for 'encoding=None'
                  (-X warn_default_encoding)
PYTHONWARNINGS  : warning control (-W)
";

/// The text of a CPython fatal configuration error.
fn fatal(function: &str, message: &str, state: &str) -> CliError {
    CliError::Fatal(format!(
        "Fatal Python error: {function}: {message}\nPython runtime state: {state}\n\n"
    ))
}

/// Whether the command line turns the tracing JIT (`--jit=on`) and the baseline tier
/// (`--baseline=on`) on when no option names them.
///
/// On the instruction sets the `jit` crate
/// has backends for (arm64, x86-64), off elsewhere (ADR 0083, "Default policy revisited").
pub const TIERS_BY_DEFAULT: bool = cfg!(any(target_arch = "aarch64", target_arch = "x86_64"));

/// Parses an interpreter command line (without the program name) and the environment
/// `env` reads (CPython 3.15.2 semantics, probed).
///
/// Short options cluster (`-uq`, `-OO`, `-bb`); `-c`, `-m`, `-W` and `-X` take the rest
/// of their argument or the next one; `-c` and `-m` end the options, as do `--`, `-` and
/// the first argument not starting with `-`. `sys.argv` is the remaining arguments with
/// `-c`/`-m` in front for those targets, `['']` when nothing is left. Environment values
/// follow `Python/initconfig.c`: empty values are unset; the integer flags
/// (`PYTHONOPTIMIZE`, `PYTHONDEBUG`, `PYTHONUNBUFFERED`, `PYTHONNOUSERSITE`) read a
/// non-negative integer and treat any other text as 1.
///
/// The tracing JIT and the baseline tier start on ([`TIERS_BY_DEFAULT`]); `--jit=off` and
/// `--baseline=off` turn them off, and `--record` turns the JIT off (its recorder takes the
/// trips).
///
/// # Errors
/// [`CliError::Usage`] for an unknown option or a missing option argument;
/// [`CliError::Fatal`] for an invalid `PYTHONHASHSEED`, `PYTHONUTF8`, `-X utf8`,
/// `int_max_str_digits`, `cpu_count`, `lazy_imports` or `pathconfig_warnings` value, and for `-X gil` or
/// `PYTHON_GIL` other than `1` (x2 has no free-threaded mode).
pub fn parse_command_line(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Command, CliError> {
    if let Some(command) = parse_bun_command_line(args, env) {
        return command;
    }
    parse_python_command_line(args, env, false)
}

/// A standalone's arguments belong to its application, including `-e`, `--help`, etc.
/// # Errors
/// Returns initialization errors from the runtime command-line configuration.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn standalone_command(filename: String, source: String, args: &[String]) -> Result<Command, CliError> {
    let mut command_line = vec!["-I".to_owned(), "--".to_owned(), filename.clone()];
    command_line.extend_from_slice(args);
    let options = env::var("BUN_OPTIONS").map(|text| shell_split(&text)).unwrap_or_default();
    let mut flags = BunFlags::default();
    for arg in options.iter().map(String::as_str).chain(crate::standalone::flags().split('\0')) {
        match arg {
            "--version" | "-v" => return Ok(Command::Print("1.4.4\n".to_owned())),
            "--revision" => return Ok(Command::Print("1.4.4+38afee6c8\n".to_owned())),
            _ => { flags.take(arg); }
        }
    }
    let mut command = parse_python_command_line(&command_line, &|_| None, true)?;
    if let Command::Run(invocation) = &mut command {
        flags.apply(invocation);
        invocation.target = Target::JsSource { filename, source };
    }
    Ok(command)
}

/// Start the bundled test runner with the same profiling and GC options for its workers.
fn bun_test_source(flags: BunFlags) -> String {
    let mut source = String::from(
        "import { main } from \"internal:bun/test/cli\";\nawait main(process.argv.slice(1), [",
    );
    for (flag, enabled) in [
        ("--cpu-prof", flags.profiles.cpu),
        ("--cpu-prof-md", flags.profiles.cpu_md),
        ("--heap-prof", flags.profiles.heap),
        ("--heap-prof-md", flags.profiles.heap_md),
        ("--js-keep-dead-locals", flags.js_keep_dead_locals),
    ] {
        if enabled {
            let _ = write!(source, "\"{flag}\",");
        }
    }
    source.push_str("]);\n");
    source
}

/// These `bun test` options consume their next argument even if it spells a runtime
/// flag (e.g. `test -t --cpu-prof`). `--bail` consumes only a decimal count.
/// Matches `VALUE_FLAGS` and their aliases in `internal:bun/test/cli.ts`.
fn takes_test_value(arg: &str) -> bool {
    matches!(arg, "--timeout" | "--rerun-each" | "--retry" | "--seed" | "-t" | "--grep"
        | "--test-name-pattern" | "--reporter" | "--reporter-outfile" | "--max-concurrency"
        | "--path-ignore-patterns" | "-r" | "--require" | "--import" | "--preload"
        | "-c" | "--config" | "--cwd" | "--shard")
}

/// Bun's command line, when the first argument (after Bun's runtime flags) is one of its
/// commands or a JavaScript/TypeScript file:
///
/// - `x2 run FILE [args...]` and `x2 FILE.js [args...]` run the file;
/// - `x2 -e CODE [args...]` / `--eval` runs `CODE` as a module named `[eval]` in the current
///   directory; `x2 -p CODE` / `--print` prints the value of the script `CODE`;
/// - `x2 test [args...]` runs Bun's test runner (`internal:bun/test/cli`).
///
/// `BUN_OPTIONS` (split as a shell would) adds Bun's runtime flags to these command lines, as
/// if before the arguments. Its other options are skipped, the value of one that takes a value
/// included ([`BunFlags::take_options`]): they never become the command or the file, nor
/// arguments of the program. Bun's runtime flags (including [`ProfileOptions`], `--no-ffi-cc`
/// and `--no-addons`) may stand before
/// the command, between `run` and its file, or among `test`'s options. `--no-addons` sets [`Invocation::no_addons`] and
/// `--no-ffi-cc` is accepted and ignored (`bun:ffi`'s `cc` never compiles). `process.argv` is `[execPath, ...args]` for `-e`, `-p` and
/// `test`. `None` for every other command line, which is CPython's.
fn parse_bun_command_line(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<Result<Command, CliError>> {
    let options = env("BUN_OPTIONS");
    let mut flags = BunFlags::default();
    if let Some(options) = &options {
        flags.take_options(options);
    }
    let mut index = 0;
    while index < args.len() && flags.take(&args[index]) {
        index += 1;
    }
    let first = args.get(index)?;
    let rest = &args[index + 1..];
    let as_module = |filename: String, source: String, rest: &[String], flags: BunFlags| {
        let mut python = vec!["-c".to_owned(), String::new()];
        python.extend(rest.iter().cloned());
        let mut command = parse_python_command_line(&python, env, true)?;
        if let Command::Run(invocation) = &mut command {
            invocation.target = Target::JsSource { filename, source };
            flags.apply(invocation);
        }
        Ok(command)
    };
    let as_file = |file_and_args: &[String], flags: BunFlags| {
        let mut python = vec!["--".to_owned()];
        python.extend(file_and_args.iter().cloned());
        let mut command = parse_python_command_line(&python, env, false)?;
        if let Command::Run(invocation) = &mut command {
            flags.apply(invocation);
        }
        Ok(command)
    };
    let in_cwd = |name: &str| {
        env::current_dir().map_or_else(|_| name.to_owned(), |cwd| cwd.join(name).to_string_lossy().into_owned())
    };
    Some(match first.as_str() {
        "run" => {
            let mut at = 0;
            while at < rest.len() && flags.take(&rest[at]) {
                at += 1;
            }
            if at == rest.len() {
                return Some(Err(CliError::Usage("x2 run: missing the file to run".to_owned())));
            }
            as_file(&rest[at..], flags)
        }
        "-e" | "--eval" | "-p" | "--print" => {
            let Some((code, rest)) = rest.split_first() else {
                return Some(Err(CliError::Usage(format!("{first} requires an argument"))));
            };
            let source = if first == "-p" || first == "--print" {
                format!("console.log((0, eval)({}));\n", js_string_literal(code))
            } else {
                code.clone()
            };
            as_module(in_cwd("[eval]"), source, rest, flags)
        }
        "test" => {
            let mut tokens = args.to_vec();
            let mut literal = false;
            let mut value = false;
            tokens.extract_if(index + 1.., |arg| {
                if literal || std::mem::take(&mut value) {
                    return false;
                }
                literal = arg == "--";
                value = takes_test_value(arg);
                flags.take(arg)
            }).for_each(drop);
            // An `internal:` name keeps the runner's own frames out of reported stacks.
            as_module(
                "internal:bun/test/main".to_owned(),
                bun_test_source(flags),
                &tokens[index + 1..],
                flags,
            )
        }
        file if is_ts_or_js_file(Path::new(file)) && (index > 0 || options.is_some()) => {
            as_file(&args[index..], flags)
        }
        _ => return None,
    })
}

/// Bun's runtime flags that x2's front end takes.
#[derive(Clone, Copy, Default)]
struct BunFlags {
    no_addons: bool,
    js_keep_dead_locals: bool,
    experimental_stream_iter: bool,
    profiles: ProfileOptions,
}

impl BunFlags {
    /// Records `arg` when it is one of the flags; whether it was.
    fn take(&mut self, arg: &str) -> bool {
        match arg {
            "--no-ffi-cc" => {}
            "--no-addons" => self.no_addons = true,
            "--js-keep-dead-locals" => self.js_keep_dead_locals = true,
            "--experimental-stream-iter" => self.experimental_stream_iter = true,
            // Node's flags that gate tests of internals and experiments: accepted, without
            // effect here (x2 has no `internal/*` modules).
            "--expose-internals" | "--experimental-quic" => {}
            // Node's warning switches: `internal:options` reads them from `process.execArgv`
            // (the value ones in their `--name=value` form).
            "--no-warnings" | "--no-deprecation" | "--throw-deprecation" | "--trace-deprecation" | "--trace-warnings"
            | "--pending-deprecation" => {}
            _ if arg.starts_with("--disable-warning=") || arg.starts_with("--redirect-warnings=") => {}
            _ => return self.profiles.take(arg),
        }
        true
    }

    /// Takes the runtime flags of `BUN_OPTIONS` (`text`). Bun's other options are skipped, with
    /// the value of those that take one: x2 runs no preloads (`--preload`, `-r`, `--require`,
    /// `--import`) and has no `--cwd`, `--env-file`, `--define`, ….
    fn take_options(&mut self, text: &str) {
        let mut words = shell_split(text).into_iter();
        while let Some(word) = words.next() {
            let takes_value = matches!(word.as_str(), "-r" | "--preload" | "--require" | "--import"
                | "--cwd" | "--env-file" | "-d" | "--define" | "-l" | "--loader" | "--conditions"
                | "--tsconfig-override" | "--title" | "--console-depth" | "--port");
            if !self.take(&word) && takes_value {
                words.next();
            }
        }
    }

    fn apply(self, invocation: &mut Invocation) {
        invocation.no_addons = self.no_addons;
        invocation.config.js_keep_dead_locals = self.js_keep_dead_locals;
        invocation.experimental_stream_iter = self.experimental_stream_iter;
        invocation.profiles = self.profiles;
    }
}

/// `text` split into words as a POSIX shell would (whitespace separates; single quotes,
/// double quotes with `\`-escapes of `"`, `\\`, `$` and `` ` ``, and backslash escapes
/// outside quotes), without expansion. Bun reads `BUN_OPTIONS` this way.
fn shell_split(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.peek() {
                            Some(&next @ ('"' | '\\' | '$' | '`')) => {
                                word.push(next);
                                chars.next();
                            }
                            Some('\n') => {
                                chars.next();
                            }
                            _ => word.push('\\'),
                        },
                        c => word.push(c),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some('\n') | None => {}
                    Some(next) => word.push(next),
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// `text` as a JavaScript double-quoted string literal.
fn js_string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// CPython's command line ([`parse_command_line`] without the Bun commands).
fn parse_python_command_line(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    js_source: bool,
) -> Result<Command, CliError> {
    let mut config = VmConfig {
        jit: TIERS_BY_DEFAULT,
        baseline: if TIERS_BY_DEFAULT {
            Baseline::On
        } else {
            Baseline::Off
        },
        jit_perf: if env(crate::state::VTUNE_COLLECTOR).is_some_and(|path| !path.is_empty()) {
            crate::state::JitPerf::Vtune
        } else {
            crate::state::JitPerf::Off
        },
        ..VmConfig::default()
    };
    let mut flags = Flags::default();
    let mut profiles = ProfileOptions::default();
    let mut xoptions: Vec<(String, Option<String>)> = Vec::new();
    let mut first_cpu_count = None;
    let mut bytes_warning = 0_u8;
    let mut command_warnings = Vec::new();
    let mut version = 0_u8;
    let mut record_file = None;
    let mut command = None;
    let mut module_name = None;
    let mut index = 0;
    'options: while let Some(arg) = args.get(index) {
        if arg == "--" {
            index += 1;
            break;
        }
        if arg == "-" || !arg.starts_with('-') {
            break;
        }
        index += 1;
        if let Some(long) = arg.strip_prefix("--") {
            match long {
                "help" => return Ok(Command::Help),
                "help-env" => return Ok(Command::Print(HELP_ENV.to_owned())),
                "help-xoptions" => return Ok(Command::Print(HELP_XOPTIONS.to_owned())),
                "help-all" => {
                    let program = env::args_os().next().map_or_else(
                        || "x2".to_owned(),
                        |name| name.to_string_lossy().into_owned(),
                    );
                    return Ok(Command::Print(format!(
                        "{}\n{HELP_XOPTIONS}\n{HELP_ENV}",
                        help_text(&program)
                    )));
                }
                "version" => version = version.saturating_add(1),
                _ if profiles.take(arg) => {}
                _ => x2_option(long, arg, &mut config, &mut record_file)?,
            }
            continue;
        }
        let cluster = &arg[1..];
        for (offset, option) in cluster.char_indices() {
            if matches!(option, 'c' | 'm' | 'W' | 'X') {
                let rest = &cluster[offset + option.len_utf8()..];
                let value = if rest.is_empty() {
                    let value = args.get(index).ok_or_else(|| {
                        CliError::Usage(format!("Argument expected for the -{option} option"))
                    })?;
                    index += 1;
                    value.as_str()
                } else {
                    rest
                };
                match option {
                    'c' => {
                        command = Some(value.to_owned());
                        break 'options;
                    }
                    'm' => {
                        module_name = Some(value.to_owned());
                        break 'options;
                    }
                    'W' => push_unique(&mut command_warnings, value.to_owned()),
                    _ => {
                        // CPython config reads the first occurrence; sys._xoptions keeps the last.
                        if first_cpu_count.is_none()
                            && (value == "cpu_count" || value.starts_with("cpu_count="))
                        {
                            first_cpu_count = Some(value);
                        }
                        push_xoption(&mut xoptions, value);
                    }
                }
                continue 'options;
            }
            match option {
                'b' => bytes_warning = bytes_warning.saturating_add(1),
                'B' => flags.dont_write_bytecode = true,
                'd' => flags.debug = true,
                'E' => flags.ignore_environment = true,
                'h' | '?' => return Ok(Command::Help),
                'i' => {
                    flags.inspect = true;
                    flags.interactive = true;
                }
                'I' => flags.isolated = true,
                'O' => flags.optimize = flags.optimize.saturating_add(1),
                'P' => flags.safe_path = true,
                'q' => flags.quiet = true,
                // Hash randomization is always on; CPython keeps `-R` for compatibility.
                'R' => {}
                's' => flags.no_user_site = true,
                'S' => flags.no_site = true,
                'u' => flags.unbuffered = true,
                'V' => version = version.saturating_add(1),
                'v' => flags.verbose = flags.verbose.saturating_add(1),
                'x' => flags.skip_first_line = true,
                _ => return Err(CliError::Usage(format!("Unknown option: -{option}"))),
            }
        }
    }
    if version > 0 {
        return Ok(Command::Version(version));
    }
    if config.gc_stress && config.gc_at.is_some() {
        return Err(CliError::Usage(
            "--gc-at and --gc-stress cannot be used together".to_owned(),
        ));
    }
    // The text recorder takes every trip under `--record`: the tracing JIT's thresholds and
    // engine would only change which loops it records.
    if config.record != Record::Off {
        config.jit = false;
        config.jit_stress = false;
    }
    let cwd = env::current_dir().ok();
    // A `._pth` file overrides `sys.path` and implies isolated mode without `site` (unless it
    // has an `import site` line).
    let underpth =
        underpth_file(cwd.as_deref()).map(|(directory, text)| underpth_path(&directory, &text));
    if let Some((_, site)) = &underpth {
        flags.isolated = true;
        flags.no_site = !site;
    }
    if flags.isolated {
        flags.ignore_environment = true;
        flags.no_user_site = true;
        flags.safe_path = true;
    }
    let ignore_environment = flags.ignore_environment;
    let environment = |name: &str| {
        if ignore_environment {
            None
        } else {
            env(name).filter(|value| !value.is_empty())
        }
    };
    let int_flag = |name: &str| {
        environment(name).map(|value| value.parse::<u32>().unwrap_or(1).min(u32::from(u8::MAX)))
    };
    if let Some(level) = int_flag("PYTHONDEBUG") {
        flags.debug |= level > 0;
    }
    if let Some(level) = int_flag("PYTHONOPTIMIZE") {
        flags.optimize = flags.optimize.max(level as u8);
    }
    if let Some(level) = int_flag("PYTHONUNBUFFERED") {
        flags.unbuffered |= level > 0;
    }
    if let Some(level) = int_flag("PYTHONNOUSERSITE") {
        flags.no_user_site |= level > 0;
    }
    flags.dont_write_bytecode |= environment("PYTHONDONTWRITEBYTECODE").is_some();
    flags.inspect |= environment("PYTHONINSPECT").is_some();
    flags.fault_handler =
        xoption(&xoptions, "faulthandler").is_some() || environment("PYTHONFAULTHANDLER").is_some();
    flags.safe_path |= environment("PYTHONSAFEPATH").is_some();
    flags.dev_mode = xoption(&xoptions, "dev").is_some() || environment("PYTHONDEVMODE").is_some();
    if let Some(level) = int_flag("PYTHONVERBOSE") {
        flags.verbose = flags.verbose.max(level as u8);
    }
    flags.warn_default_encoding = xoption(&xoptions, "warn_default_encoding").is_some()
        || environment("PYTHONWARNDEFAULTENCODING").is_some();
    flags.utf8_mode = match xoption(&xoptions, "utf8") {
        Some(XValue::Bare | XValue::Text("1")) => true,
        Some(XValue::Text("0")) => false,
        Some(XValue::Text(_)) => {
            return Err(fatal(
                "preconfig_init_utf8_mode",
                "invalid -X utf8 option value",
                "preinitializing",
            ));
        }
        None => match environment("PYTHONUTF8").as_deref() {
            Some("0") => false,
            None | Some("1") => true,
            Some(_) => {
                return Err(fatal(
                    "preconfig_init_utf8_mode",
                    "invalid PYTHONUTF8 environment variable value",
                    "preinitializing",
                ));
            }
        },
    };
    config.hash_seed = match environment("PYTHONHASHSEED").as_deref() {
        None | Some("random") => None,
        Some(text) => Some(
            text.parse::<u64>()
                .ok()
                .filter(|seed| u32::try_from(*seed).is_ok())
                .ok_or_else(|| {
                    fatal(
                        "config_init_hash_seed",
                        "PYTHONHASHSEED must be \"random\" or an integer in range [0; 4294967295]",
                        "preinitialized",
                    )
                })?,
        ),
    };
    if let Some(value) = environment("PYTHON_GIL") {
        gil_option(&value)?;
    }
    if let Some(value) = xoption(&xoptions, "gil") {
        gil_option(value.text().unwrap_or(""))?;
    }
    match xoption(&xoptions, "frozen_modules") {
        None | Some(XValue::Bare | XValue::Text("on" | "off")) => {}
        Some(XValue::Text(_)) => {
            return Err(CliError::Fatal(
                "Fatal Python error: bad value for option -X frozen_modules (expected \"on\" or \"off\")\nPython runtime state: preinitialized\n\n"
                    .to_owned(),
            ));
        }
    }
    flags.import_time = match xoption(&xoptions, "importtime") {
        Some(value) => import_time_level(value.text(), "-X importtime")?,
        None => match environment("PYTHONPROFILEIMPORTTIME") {
            Some(value) => import_time_level(Some(&value), "PYTHONPROFILEIMPORTTIME")?,
            None => 0,
        },
    };
    flags.lazy_imports = match xoption(&xoptions, "lazy_imports") {
        Some(value) => lazy_imports_all(value.text(), "-X lazy_imports")?,
        None => match environment("PYTHON_LAZY_IMPORTS") {
            Some(value) => lazy_imports_all(Some(&value), "PYTHON_LAZY_IMPORTS")?,
            None => false,
        },
    };
    match xoption(&xoptions, MP_START_METHOD_OPTION) {
        Some(value) => mp_start_method(value.text(), "-X mp_start_method")?,
        None => {
            if let Some(value) = environment(MP_START_METHOD_VARIABLE) {
                mp_start_method(Some(&value), MP_START_METHOD_VARIABLE)?;
            }
        }
    }
    let native_stdlib = match xoption(&xoptions, NATIVE_STDLIB_OPTION) {
        Some(value) => native_stdlib_setting(value.text(), "-X native_stdlib")?,
        None => match environment(NATIVE_STDLIB_VARIABLE) {
            Some(value) => native_stdlib_setting(Some(&value), NATIVE_STDLIB_VARIABLE)?,
            None => import::NativeStdlib::On,
        },
    };
    let leaves_off = match xoption(&xoptions, LEAVES_OPTION) {
        Some(value) => leaves_setting(value.text(), "-X x2_leaves")?,
        None => match environment(LEAVES_VARIABLE) {
            Some(value) => leaves_setting(Some(&value), LEAVES_VARIABLE)?,
            None => false,
        },
    };
    match xoption(&xoptions, "pathconfig_warnings") {
        Some(value) => pathconfig_warnings(
            value.text(),
            "-X pathconfig_warnings=n: n is missing or invalid",
        )?,
        None => {
            if let Some(value) = environment("PYTHON_PATHCONFIG_WARNINGS") {
                pathconfig_warnings(
                    Some(&value),
                    "PYTHON_PATHCONFIG_WARNINGS=N: N is missing or invalid",
                )?;
            }
        }
    }
    let int_max_str_digits = match xoption(&xoptions, "int_max_str_digits") {
        Some(value) => Some(digit_limit(value.text(), "-X int_max_str_digits")?),
        None => match environment("PYTHONINTMAXSTRDIGITS") {
            Some(value) => Some(digit_limit(Some(value.as_str()), "PYTHONINTMAXSTRDIGITS")?),
            None => None,
        },
    };
    // CPython parses the variable first (an invalid one fails even under `-X cpu_count`).
    let env_cpu_count = match environment("PYTHON_CPU_COUNT") {
        Some(value) => parse_cpu_count(Some(&value), false)?,
        None => -1,
    };
    let cpu_count = match first_cpu_count {
        Some(option) => parse_cpu_count(option.strip_prefix("cpu_count="), true)?,
        None => env_cpu_count,
    };
    let tracemalloc = match xoption(&xoptions, "tracemalloc") {
        Some(XValue::Bare) => 1,
        Some(XValue::Text(text)) => frame_count(text, "-X tracemalloc=NFRAME")?,
        None => match environment("PYTHONTRACEMALLOC") {
            Some(text) => frame_count(&text, "PYTHONTRACEMALLOC")?,
            None => 0,
        },
    };
    let mut warnoptions = Vec::new();
    if flags.dev_mode {
        push_unique(&mut warnoptions, "default".to_owned());
    }
    if let Some(value) = environment("PYTHONWARNINGS") {
        for option in value.split(',').filter(|option| !option.is_empty()) {
            push_unique(&mut warnoptions, option.to_owned());
        }
    }
    for option in command_warnings {
        push_unique(&mut warnoptions, option);
    }
    let rest = &args[index..];
    let (target, mut argv) = if let Some(code) = command {
        (Target::Command(code), vec!["-c".to_owned()])
    } else if let Some(name) = module_name {
        (Target::Module(name), vec!["-m".to_owned()])
    } else if let Some(script) = rest.first().filter(|script| *script != "-") {
        (Target::Script(script.clone()), Vec::new())
    } else {
        (Target::Stdin, Vec::new())
    };
    // The source language is known only after the runtime options. Keep explicit
    // thresholds (even those equal to the Python defaults) independent of it.
    let js = js_source || matches!(&target, Target::Script(file) if is_ts_or_js_file(Path::new(file)));
    config.warm_up_for(js);
    argv.extend(rest.iter().cloned());
    if argv.is_empty() {
        argv.push(String::new());
    }
    let (path0, path) = match underpth {
        Some((entries, _)) => (None, entries),
        None => search_path(&target, &flags, environment("PYTHONPATH"), cwd.as_deref()),
    };
    Ok(Command::Run(Box::new(Invocation {
        target,
        argv,
        path,
        path0,
        config,
        flags,
        xoptions,
        bytes_warning,
        warnoptions,
        int_max_str_digits,
        cpu_count,
        record_file,
        tracemalloc,
        profiles,
        no_addons: false,
        experimental_stream_iter: false,
        leaves_off,
        native_stdlib,
        cwd,
    })))
}

/// How many of the command line's last arguments end `sys.argv` unchanged.
///
/// Those are the ones after
/// the target ([`parse_command_line`] puts `-c`/`-m` in front of them), none when nothing
/// follows the options (`sys.argv` is then `['']`).
pub fn trailing_argv(invocation: &Invocation) -> usize {
    let marker = usize::from(matches!(
        invocation.target,
        Target::Command(_) | Target::Module(_) | Target::JsSource { .. }
    ));
    if invocation.target == Target::Stdin && invocation.argv == [String::new()] {
        0
    } else {
        invocation.argv.len() - marker
    }
}

/// Puts the OS arguments `raw` that are not valid UTF-8 into the last `raw.len()` items of
/// `sys.argv`.
///
/// They are decoded as CPython decodes the command line (`Py_DecodeLocale`: UTF-8 with
/// `surrogateescape`, so `os.fsencode(sys.argv[i])` gives the bytes back).
///
/// # Errors
/// Whatever reading or storing `sys.argv` raises.
pub fn decode_os_argv(vm: &mut VmThread, raw: &[std::ffi::OsString]) -> PyResult<()> {
    let sys = vm.sys_module();
    let Some(argv) = sys_attribute(vm, sys, "argv") else {
        return Ok(());
    };
    let length = objects::container::len(&mut vm.rt, argv)?;
    let Some(first) = length.checked_sub(raw.len()) else {
        return Ok(());
    };
    for (offset, arg) in raw.iter().enumerate() {
        if arg.to_str().is_some() {
            continue;
        }
        let text = decode_os_string(&mut vm.rt, arg)?;
        let index = Value::int((first + offset) as i64).expect("argv index");
        objects::container::setitem(&mut vm.rt, argv, index, text)?;
    }
    Ok(())
}

/// Decodes an OS name with Python's platform filesystem error handling.
pub(crate) fn decode_os_string(rt: &mut Rt, value: &std::ffi::OsStr) -> PyResult<Value> {
    if let Some(text) = value.to_str() {
        return string::from_str(rt, text);
    }
    #[cfg(unix)]
    {
        let errors = intern::intern_static(rt, "surrogateescape")?;
        objects::bytes::decode(rt, value.as_encoded_bytes(), Value::MISSING, errors)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let points: Vec<u32> = char::decode_utf16(value.encode_wide())
            .map(|point| point.map_or_else(|error| u32::from(error.unpaired_surrogate()), u32::from))
            .collect();
        string::from_code_points(rt, &points)
    }
}

/// CPython's error for a `-c` command whose bytes are not valid UTF-8.
///
/// The command decodes
/// with `surrogateescape` and `run_command` then fails to encode it back to UTF-8, at the
/// first run of escaped bytes (positions count characters). `None` for valid UTF-8.
pub fn undecodable_command(raw: &[u8]) -> Option<String> {
    let mut characters = 0;
    // (first escaped character's position, run length, its byte)
    let mut run: Option<(usize, usize, u8)> = None;
    for chunk in raw.utf8_chunks() {
        if let Some((_, length, _)) = &mut run {
            if !chunk.valid().is_empty() {
                break;
            }
            *length += chunk.invalid().len();
            continue;
        }
        characters += chunk.valid().chars().count();
        if let Some(&byte) = chunk.invalid().first() {
            run = Some((characters, chunk.invalid().len(), byte));
        }
    }
    let (start, length, byte) = run?;
    let what = if length == 1 {
        format!("character '\\udc{byte:02x}' in position {start}")
    } else {
        format!("characters in position {start}-{}", start + length - 1)
    };
    Some(format!(
        "Unable to decode the command from the command line:\nUnicodeEncodeError: 'utf-8' codec can't encode {what}: surrogates not allowed\n"
    ))
}

/// Applies one of x2's own long options (`arg` is the option as typed); `--record=FILE`
/// stores its file in `record_file`.
fn x2_option(
    long: &str,
    arg: &str,
    config: &mut VmConfig,
    record_file: &mut Option<String>,
) -> Result<(), CliError> {
    let invalid = || CliError::Usage(format!("Invalid value for option: {arg}"));
    match long {
        "driver=match" => config.driver = Driver::Match,
        #[cfg(not(target_family = "wasm"))]
        "driver=threaded" => config.driver = Driver::Threaded,
        #[cfg(target_family = "wasm")]
        "driver=threaded" => {
            return Err(CliError::Usage(
                "threaded dispatch is unavailable on WebAssembly".into(),
            ));
        }
        #[cfg(target_family = "wasm")]
        "jit=on" | "jit-stress" | "baseline=on" | "baseline=always" | "baseline-stress" => {
            return Err(CliError::Usage(
                "JIT compilation is unavailable on WebAssembly".into(),
            ));
        }
        "gc-stress" => config.gc_stress = true,
        "gc-verify" => config.gc_verify = true,
        "js-keep-dead-locals" => config.js_keep_dead_locals = true,
        "gc-stats" => config.gc_stats = true,
        "no-quicken" => config.quicken = Quicken::Off,
        "deopt-stress" => config.quicken = Quicken::DeoptStress,
        "cache-stats" => config.cache_stats = true,
        "step-reenter" => config.step_reenter = true,
        "no-hot" => config.hot = false,
        "record" => {
            config.record = Record::Stderr;
            *record_file = None;
        }
        #[cfg(not(target_family = "wasm"))]
        "jit=on" => config.jit = true,
        "jit=off" => {
            config.jit = false;
            config.jit_stress = false;
        }
        "baseline=off" => config.baseline = Baseline::Off,
        #[cfg(not(target_family = "wasm"))]
        "baseline=on" => config.baseline = Baseline::On,
        #[cfg(not(target_family = "wasm"))]
        "baseline=always" => config.baseline = Baseline::Always,
        #[cfg(not(target_family = "wasm"))]
        "baseline-stress" => config.baseline_stress = true,
        #[cfg(not(target_family = "wasm"))]
        "jit-stress" => {
            config.jit = true;
            config.jit_stress = true;
        }
        "jit-perf" => config.jit_perf = crate::state::JitPerf::Jitdump,
        "thread-stress" => config.thread_stress = Some(0),
        _ => {
            if let Some(seed) = long.strip_prefix("deopt-seed=") {
                config.deopt_seed = parse_seed(seed).ok_or_else(invalid)?;
            } else if let Some(seed) = long.strip_prefix("thread-stress=") {
                config.thread_stress = Some(parse_seed(seed).ok_or_else(invalid)?);
            } else if let Some(ordinal) = long.strip_prefix("gc-at=") {
                config.gc_at = Some(ordinal.parse().map_err(|_| invalid())?);
            } else if let Some(threshold) = long.strip_prefix("hot-loop=") {
                config.hot_loop = parse_threshold(threshold).ok_or_else(invalid)?;
            } else if let Some(threshold) = long.strip_prefix("hot-func=") {
                config.warmup.calls = Some(parse_threshold(threshold).ok_or_else(invalid)?);
            } else if let Some(threshold) = long.strip_prefix("baseline-hotfunc=") {
                config.baseline_hotfunc = Some(parse_threshold(threshold).ok_or_else(invalid)?);
            } else if let Some(mib) = long.strip_prefix("baseline-maxmcode=") {
                let mib = mib
                    .parse::<usize>()
                    .ok()
                    .filter(|mib| (1..=128).contains(mib));
                config.baseline_maxmcode = mib.ok_or_else(invalid)? << 20;
            } else if let Some(threshold) = long.strip_prefix("jit-hotloop=") {
                config.warmup.loop_edges = Some(parse_threshold(threshold).ok_or_else(invalid)?);
            } else if let Some(mib) = long.strip_prefix("jit-maxmcode=") {
                let mib = mib
                    .parse::<usize>()
                    .ok()
                    .filter(|mib| (1..=128).contains(mib));
                config.jit_maxmcode = mib.ok_or_else(invalid)? << 20;
            } else if let Some(kinds) = long.strip_prefix("jit-dump=") {
                config.jit_dump = parse_jit_dump(kinds).ok_or_else(invalid)?;
            } else if let Some(kind) = long.strip_prefix("jit-perf=") {
                config.jit_perf = match kind {
                    "jitdump" => crate::state::JitPerf::Jitdump,
                    "map" => crate::state::JitPerf::Map,
                    "vtune" => crate::state::JitPerf::Vtune,
                    _ => return Err(invalid()),
                };
            } else if let Some(file) = long.strip_prefix("record=")
                && !file.is_empty()
            {
                config.record = Record::File;
                *record_file = Some(file.to_owned());
            } else {
                return Err(CliError::Usage(format!("Unknown option: {arg}")));
            }
        }
    }
    Ok(())
}

/// `--deopt-seed=N`: decimal, or hexadecimal after `0x`, up to 64 bits.
fn parse_seed(text: &str) -> Option<u64> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// `--jit-dump=ir,asm,bc,trace`: a comma list of dump kinds.
fn parse_jit_dump(text: &str) -> Option<u8> {
    text.split(',').try_fold(0, |bits, kind| match kind {
        "ir" => Some(bits | crate::state::JIT_DUMP_IR),
        "asm" => Some(bits | crate::state::JIT_DUMP_ASM),
        "bc" => Some(bits | crate::state::JIT_DUMP_BC),
        "trace" => Some(bits | crate::state::JIT_DUMP_TRACE),
        _ => None,
    })
}

/// `--hot-loop=N`, `--hot-func=N`: decimal 1 to 65535.
fn parse_threshold(text: &str) -> Option<u16> {
    text.parse::<u16>().ok().filter(|threshold| *threshold > 0)
}

/// The `-X importtime` level: absent value or text → 1; 1 or 2; other numbers are CPython's
/// fatal `config_init_import_time` error.
fn import_time_level(value: Option<&str>, origin: &str) -> Result<u8, CliError> {
    match value.map(str::parse::<i64>) {
        None | Some(Err(_)) => Ok(1),
        Some(Ok(level @ (1 | 2))) => Ok(level as u8),
        Some(Ok(_)) => Err(fatal(
            "config_init_import_time",
            &format!("{origin}: values other than 1 and 2 are reserved for future use."),
            "preinitialized",
        )),
    }
}

/// The `lazy_imports` mode: `all` → true, `normal` → false; anything else (a bare `-X
/// lazy_imports` too) is CPython's fatal `config_init_lazy_imports` error.
fn lazy_imports_all(value: Option<&str>, origin: &str) -> Result<bool, CliError> {
    match value {
        Some("all") => Ok(true),
        Some("normal") => Ok(false),
        _ => Err(fatal(
            "config_init_lazy_imports",
            &format!("{origin}: invalid value; expected 'all' or 'normal'"),
            "preinitialized",
        )),
    }
}

/// The `-X` option that names the start method `multiprocessing` uses by default (ADR 0169).
const MP_START_METHOD_OPTION: &str = "mp_start_method";

/// The environment variable of [`MP_START_METHOD_OPTION`]; the option wins over it.
const MP_START_METHOD_VARIABLE: &str = "X2_MP_START_METHOD";

/// Validates x2's `mp_start_method` setting: `fork`, `spawn` or `forkserver`.
///
/// x2's `multiprocessing.context` reads the setting itself when the default start method is
/// first needed (ADR 0169); this only refuses a value it could not use, a bare
/// `-X mp_start_method` included, before the program starts.
fn mp_start_method(value: Option<&str>, origin: &str) -> Result<(), CliError> {
    match value {
        Some("fork" | "spawn" | "forkserver") => Ok(()),
        _ => Err(fatal(
            "config_init_mp_start_method",
            &format!("{origin}: invalid value; expected 'fork', 'spawn' or 'forkserver'"),
            "preinitialized",
        )),
    }
}

/// The `-X` option that turns the `_x2_*` leaf accelerators off (`x2_leaves=off`) or on.
const LEAVES_OPTION: &str = "x2_leaves";

/// The environment variable of [`LEAVES_OPTION`]; the option wins over it.
const LEAVES_VARIABLE: &str = "X2_LEAVES";

/// The `-X` option that chooses which native library modules run (ADR 0217).
const NATIVE_STDLIB_OPTION: &str = "native_stdlib";

/// The environment variable of [`NATIVE_STDLIB_OPTION`]; the option wins over it.
const NATIVE_STDLIB_VARIABLE: &str = "X2_NATIVE_STDLIB";

/// A `native_stdlib` setting: `on`, `off`, or a comma-separated list of the module names whose
/// ports stay off; anything else, a bare `-X native_stdlib` included, is refused before the
/// program starts.
fn native_stdlib_setting(value: Option<&str>, origin: &str) -> Result<import::NativeStdlib, CliError> {
    match value {
        Some("on") => Ok(import::NativeStdlib::On),
        Some("off") => Ok(import::NativeStdlib::Off),
        Some(names) if names.split(',').all(is_module_name) => Ok(import::NativeStdlib::Except(
            names.split(',').map(str::to_owned).collect(),
        )),
        _ => Err(fatal(
            "config_init_native_stdlib",
            &format!(
                "{origin}: invalid value; expected 'on', 'off' or a comma-separated list of module names"
            ),
            "preinitialized",
        )),
    }
}

/// Whether `name` is a dotted module name: identifiers joined by dots.
fn is_module_name(name: &str) -> bool {
    name.split('.').all(|part| {
        part.chars().next().is_some_and(|first| first == '_' || first.is_alphabetic())
            && part.chars().all(|c| c == '_' || c.is_alphanumeric())
    })
}

/// Whether an `x2_leaves` setting turns the leaf accelerators off: `off` does, `on` does not;
/// any other value, a bare `-X x2_leaves` included, is refused before the program starts.
fn leaves_setting(value: Option<&str>, origin: &str) -> Result<bool, CliError> {
    match value {
        Some("on") => Ok(false),
        Some("off") => Ok(true),
        _ => Err(fatal(
            "config_init_x2_leaves",
            &format!("{origin}: invalid value; expected 'on' or 'off'"),
            "preinitialized",
        )),
    }
}

/// Validates a `pathconfig_warnings` value: an integer 0 or 1 (leading blanks allowed) or
/// an empty `-X` value; x2's path configuration never warns, so the value has no effect.
/// `message` is CPython's error text for the option's origin.
fn pathconfig_warnings(value: Option<&str>, message: &str) -> Result<(), CliError> {
    let valid = value.is_some_and(|text| {
        text.is_empty() || matches!(text.trim_start().parse::<i64>(), Ok(0 | 1))
    });
    if valid {
        Ok(())
    } else {
        Err(fatal(
            "config_init_pathconfig_warnings",
            message,
            "preinitialized",
        ))
    }
}

/// The configured CPU count: `default` or a positive C int.
fn parse_cpu_count(value: Option<&str>, wide: bool) -> Result<i32, CliError> {
    if value == Some("default") {
        return Ok(-1);
    }
    value
        .and_then(|text| {
            // CPython uses wcstol for command-line options and strtol for the environment.
            text.trim_start_matches(|c: char| {
                if wide {
                    c.is_whitespace()
                } else {
                    matches!(c, ' ' | '\t'..='\r')
                }
            })
            .parse::<i32>()
            .ok()
        })
        .filter(|&count| count > 0)
        .ok_or_else(|| {
            fatal(
                "config_init_cpu_count",
                "-X cpu_count=n option: n is missing or an invalid number, n must be greater than 0",
                "preinitialized",
            )
        })
}

/// A `tracemalloc` frame count: a non-negative C int (CPython's `config_init_tracemalloc`;
/// counts past 65535 fail later, when tracing starts).
fn frame_count(text: &str, origin: &str) -> Result<u32, CliError> {
    text.parse::<i32>()
        .ok()
        .and_then(|count| u32::try_from(count).ok())
        .ok_or_else(|| {
            fatal(
                "config_init_tracemalloc",
                &format!("{origin}: invalid number of frames"),
                "preinitialized",
            )
        })
}

/// The `int_max_str_digits` limit: 0 (unlimited) or at least 640.
fn digit_limit(value: Option<&str>, origin: &str) -> Result<usize, CliError> {
    value
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit == 0 || *limit >= 640)
        .ok_or_else(|| {
            fatal(
                "config_init_int_max_str_digits",
                &format!("{origin}: invalid limit; must be >= 640 or 0 for unlimited."),
                "preinitialized",
            )
        })
}

/// Appends `option` unless it is already present (CPython keeps the first occurrence).
fn push_unique(options: &mut Vec<String>, option: String) {
    if !options.contains(&option) {
        options.push(option);
    }
}

/// Records `-X name[=value]`; a repeated name keeps its place and takes the new value.
fn push_xoption(options: &mut Vec<(String, Option<String>)>, text: &str) {
    let (name, value) = match text.split_once('=') {
        Some((name, value)) => (name, Some(value.to_owned())),
        None => (text, None),
    };
    if let Some(entry) = options.iter_mut().find(|(known, _)| known == name) {
        entry.1 = value;
    } else {
        options.push((name.to_owned(), value));
    }
}

/// Checks a `PYTHON_GIL` or `-X gil` value as CPython's default (GIL) build does
/// (`config_read_gil`): `1` keeps the GIL, `0` is refused because x2 has no free-threaded
/// mode (`docs/design/free-threading.md`), anything else is invalid.
fn gil_option(value: &str) -> Result<(), CliError> {
    match value {
        "1" => Ok(()),
        "0" => Err(fatal(
            "config_read_gil",
            "Disabling the GIL is not supported by this build",
            "preinitialized",
        )),
        _ => Err(fatal(
            "config_read_gil",
            "PYTHON_GIL / -X gil must be \"0\" or \"1\"",
            "preinitialized",
        )),
    }
}

/// The value given with `-X name`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum XValue<'a> {
    /// `-X name`.
    Bare,
    /// `-X name=text`.
    Text(&'a str),
}

impl<'a> XValue<'a> {
    /// The text after `=`, `None` for a bare option.
    const fn text(self) -> Option<&'a str> {
        match self {
            Self::Bare => None,
            Self::Text(text) => Some(text),
        }
    }
}

/// The value of `-X name`, if given.
fn xoption<'a>(options: &'a [(String, Option<String>)], name: &str) -> Option<XValue<'a>> {
    options
        .iter()
        .find(|(known, _)| known == name)
        .map(|(_, value)| value.as_deref().map_or(XValue::Bare, XValue::Text))
}

/// `sys.path` for `target` as CPython's `getpath` builds it: the target's entry (unless
/// `-P`), and the rest: `PYTHONPATH` entries made absolute against the current directory (an
/// empty entry is the current directory), then `<prefix>/lib/python315.zip`, the standard
/// library, x2's own extension directory and the standard library's `lib-dynload` (ADR 0082:
/// x2's `_tkinter` must be found before the CPython binary of that name, which is refused).
///
/// The target's entry is the `realpath` of a script's directory, the current directory for
/// `-m`, and `''` for `-c` and stdin; it is inserted after `site` has run (so
/// `site.removeduppaths` leaves `''` alone). Duplicates are `site`'s to remove.
fn search_path(
    target: &Target,
    flags: &Flags,
    pythonpath: Option<String>,
    cwd: Option<&Path>,
) -> (Option<String>, Vec<String>) {
    let mut entries: Vec<String> = pythonpath
        .iter()
        .flat_map(|value| value.split(':'))
        .map(|entry| cwd.map_or_else(|| entry.to_owned(), |cwd| absolute_path(entry, cwd)))
        .collect();
    let stdlib = import::default_stdlib_path();
    if let Some(library) = stdlib.parent() {
        entries.push(library.join("python315.zip").to_string_lossy().into_owned());
    }
    entries.push(stdlib.to_string_lossy().into_owned());
    #[cfg(not(target_os = "emscripten"))]
    {
        entries.extend(dynload_directory().map(|directory| directory.to_string_lossy().into_owned()));
        entries.push(stdlib.join("lib-dynload").to_string_lossy().into_owned());
    }
    let first = (!flags.safe_path).then(|| match target {
        Target::Script(script) => script_directory(script, cwd),
        Target::Module(_) => cwd.map_or_else(String::new, |cwd| cwd.display().to_string()),
        Target::Command(_) | Target::Stdin | Target::JsSource { .. } => String::new(),
    });
    (first, entries)
}

/// `os.path.abspath(path)` against `cwd`: joined, then `.`, `..` and repeated separators
/// removed lexically.
fn absolute_path(path: &str, cwd: &Path) -> String {
    let joined = cwd.join(path);
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in joined.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            Component::ParentDir => {
                parts.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    let mut absolute = String::new();
    for part in parts {
        absolute.push('/');
        absolute.push_str(&part.to_string_lossy());
    }
    if absolute.is_empty() {
        absolute.push('/');
    }
    absolute
}

/// The `realpath` of the directory of the script `script` names (CPython's `sys.path[0]`),
/// relative to the current directory `cwd`.
fn script_directory(script: &str, cwd: Option<&Path>) -> String {
    let absolute = PathBuf::from(main_path_in(script, cwd));
    if let Ok(resolved) = absolute.canonicalize() {
        return resolved.parent().map_or_else(String::new, |dir| dir.to_string_lossy().into_owned());
    }
    absolute.parent().map_or_else(String::new, |directory| {
        directory
            .canonicalize()
            .unwrap_or_else(|_| directory.to_path_buf())
            .to_string_lossy()
            .into_owned()
    })
}

/// The interpreter's [`Flags`], encoded as one immediate int.
static FLAGS: StateKey = StateKey::new("program.flags");
/// The `-X` options dict (`sys._xoptions`).
static XOPTIONS: StateKey = StateKey::new("program.xoptions");

/// What [`configure`] decided for the start-up sequence: `(sys.executable,
/// sys._base_executable, venv prefix or None, sys.path[0] entry or None, tracemalloc frames)`. Unbound when the
/// interpreter is embedded (no `site`, no start-up steps).
static STARTUP: StateKey = StateKey::new("program.startup");

/// A script target's [`main_path`], made by [`configure`] against the current directory the
/// command line was read in (`Invocation::cwd`), so running the script asks for it no again.
static MAIN_PATH: StateKey = StateKey::new("program.main_path");

/// Set once an uncaught `KeyboardInterrupt` was reported (CPython's
/// `_PyRuntime.signals.unhandled_keyboard_interrupt`): the process then ends through
/// `SIGINT` ([`exit_via_sigint`]).
static UNHANDLED_KEYBOARD_INTERRUPT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Whether a `KeyboardInterrupt` went unhandled: reported as uncaught by the program or by
/// `PyErr_Print`.
pub fn unhandled_keyboard_interrupt() -> bool {
    UNHANDLED_KEYBOARD_INTERRUPT.load(core::sync::atomic::Ordering::Relaxed)
}

/// Ends the process through `SIGINT`'s default action, so that a calling shell sees the
/// interrupt.
///
/// CPython's `exit_sigint`, bpo-1054041. Returns the status 130 to exit with
/// should the process survive or not support OS signals. Call it after the interpreter is gone.
pub fn exit_via_sigint() -> u8 {
    #[cfg(all(unix, not(target_os = "emscripten")))]
    // SAFETY: restoring a default disposition and signalling this process touch no memory.
    unsafe {
        if libc::signal(libc::SIGINT, libc::SIG_DFL) != libc::SIG_ERR {
            libc::kill(libc::getpid(), libc::SIGINT);
        }
    }
    130
}

/// The boolean [`Flags`] fields in their bit order; `optimize` sits above them.
const FLAG_BITS: usize = 17;
const OPTIMIZE_SHIFT: usize = 17;
const IMPORT_TIME_SHIFT: usize = 25;
const VERBOSE_SHIFT: usize = 27;

/// The flags as bits.
fn encode_flags(flags: Flags) -> i64 {
    let bits = [
        flags.debug,
        flags.dont_write_bytecode,
        flags.no_user_site,
        flags.no_site,
        flags.ignore_environment,
        flags.quiet,
        flags.isolated,
        flags.dev_mode,
        flags.utf8_mode,
        flags.warn_default_encoding,
        flags.safe_path,
        flags.unbuffered,
        flags.skip_first_line,
        flags.inspect,
        flags.interactive,
        flags.fault_handler,
        flags.lazy_imports,
    ];
    debug_assert_eq!(bits.len(), FLAG_BITS);
    let mut encoded = (i64::from(flags.optimize) << OPTIMIZE_SHIFT)
        | (i64::from(flags.import_time.min(3)) << IMPORT_TIME_SHIFT)
        | (i64::from(flags.verbose.min(15)) << VERBOSE_SHIFT);
    for (index, bit) in bits.into_iter().enumerate() {
        encoded |= i64::from(bit) << index;
    }
    encoded
}

/// [`encode_flags`]'s inverse.
fn decode_flags(encoded: i64) -> Flags {
    let bit = |index: usize| {
        debug_assert!(index < FLAG_BITS);
        (encoded >> index) & 1 == 1
    };
    Flags {
        debug: bit(0),
        dont_write_bytecode: bit(1),
        no_user_site: bit(2),
        no_site: bit(3),
        ignore_environment: bit(4),
        quiet: bit(5),
        isolated: bit(6),
        dev_mode: bit(7),
        utf8_mode: bit(8),
        warn_default_encoding: bit(9),
        safe_path: bit(10),
        unbuffered: bit(11),
        skip_first_line: bit(12),
        inspect: bit(13),
        interactive: bit(14),
        fault_handler: bit(15),
        lazy_imports: bit(16),
        optimize: ((encoded >> OPTIMIZE_SHIFT) & 0xff) as u8,
        import_time: ((encoded >> IMPORT_TIME_SHIFT) & 0x3) as u8,
        verbose: ((encoded >> VERBOSE_SHIFT) & 0xf) as u8,
    }
}

/// Publishes an invocation's flags, `-X` options, integer-string limit, trace-record file
/// and start-up plan on `vm`.
///
/// Call it after `Interpreter::new` and before the builtins are installed: `sys.flags`,
/// `sys._xoptions` and the standard streams are built from [`flags`] and [`xoptions`]. It
/// also locates the installation ([`locate`], from the process's `argv[0]` and `PATH`), and
/// makes [`run`] perform CPython's start-up steps (faulthandler, `site`, `sys.path[0]`,
/// interactive mode).
///
/// # Errors
/// Allocation failure while building the `-X` dict; `OSError` when the record file cannot
/// be created; `RuntimeError` when a default `multiprocessing` start method is asked for
/// (ADR 0169) and x2's own modules, which honour it, cannot be imported.
pub fn configure(vm: &mut VmThread, invocation: &Invocation) -> PyResult<()> {
    configure_process(vm, invocation)?;
    import::set_native_stdlib(vm, &invocation.native_stdlib)?;
    vm.set_state(
        &FLAGS,
        Value::int(encode_flags(invocation.flags)).expect("flags fit an immediate int"),
    );
    if invocation.flags.dev_mode {
        vm.rt.set_codec_dev_mode();
    }
    let options = dict::new(&mut vm.rt)?;
    vm.set_state(&XOPTIONS, options);
    let table = Gc::<Dict>::downcast(options).expect("dict::new returns a dict");
    for (name, value) in &invocation.xoptions {
        let key = string::from_str(&mut vm.rt, name)?;
        let value = match value {
            Some(text) => string::from_str(&mut vm.rt, text)?,
            None => Value::TRUE,
        };
        dict::setitem(&mut vm.rt, table, key, value)?;
    }
    if let Some(limit) = invocation.int_max_str_digits {
        vm.rt.shared_mut().int_max_str_digits = limit;
    }
    vm.rt.shared_mut().cpu_count = invocation.cpu_count;
    Ok(())
}

/// The part of [`configure`] that depends on the process rather than on the invocation's
/// flags and options: the record file, the `multiprocessing` start-method check, the
/// installation's location (`sys.executable` and the venv prefix, from `argv[0]`, the
/// working directory and `PATH`), `sys.path[0]`, the script's `MAIN_PATH`, the process-wide
/// JS switches and the interpreter registry's start-up record. An interpreter restored from
/// a heap image (ADR 0213) runs only this part: the rest is in the image, which is keyed by
/// the flags and options.
///
/// # Errors
/// As [`configure`].
pub fn configure_process(vm: &mut VmThread, invocation: &Invocation) -> PyResult<()> {
    // A start-up built for a heap image leaves the process's records out: this runs again
    // after the capture or restore.
    let capturing = crate::image::capturing();
    if let Some(path) = &invocation.record_file
        && !capturing
    {
        vm.set_record_file(path)?;
    }
    let origin = if xoption(&invocation.xoptions, MP_START_METHOD_OPTION).is_some() {
        Some("-X mp_start_method")
    } else if environment_flag(&invocation.flags, MP_START_METHOD_VARIABLE) {
        Some(MP_START_METHOD_VARIABLE)
    } else {
        None
    };
    if let Some(origin) = origin
        && !import::owned_library_available()
    {
        return Err(vm.rt.raise(
            Exc::RuntimeError,
            format!(
                "{origin} needs x2's own multiprocessing.context, which cannot be imported \
                 (X2_OWN_LIB=0 is set, or no user cache directory is writable)"
            ),
        ));
    }
    let program = env::args_os()
        .next()
        .map_or_default(|program| program.to_string_lossy().into_owned());
    let cwd = invocation.cwd.as_deref().unwrap_or_else(|| Path::new("/"));
    let path_variable = env::var("PATH").ok();
    let installation = locate(&program, cwd, path_variable.as_deref(), running_executable());
    let executable = string::from_str(&mut vm.rt, &installation.executable)?;
    let base_executable = string::from_str(&mut vm.rt, &installation.base_executable)?;
    let venv_prefix = match &installation.venv_prefix {
        Some(prefix) => string::from_str(&mut vm.rt, prefix)?,
        None => Value::NONE,
    };
    // `sys.path[0]` names the target's directory: a start-up built for a heap image leaves it
    // out (`configure_process` runs again after the capture or restore).
    let path0 = match &invocation.path0 {
        Some(entry) if !capturing => string::from_str(&mut vm.rt, entry)?,
        _ => Value::NONE,
    };
    let tracemalloc = Value::int(i64::from(invocation.tracemalloc)).expect("small frame count");
    let plan = objects::tuple::from_slice(
        &mut vm.rt,
        &[executable, base_executable, venv_prefix, path0, tracemalloc],
    )?;
    vm.set_state(&STARTUP, plan);
    if !capturing
        && let Target::Script(script) = &invocation.target
    {
        let path = main_path_in(script, invocation.cwd.as_deref());
        let path = string::from_str(&mut vm.rt, &path)?;
        vm.set_state(&MAIN_PATH, path);
    }
    if invocation.experimental_stream_iter {
        crate::js_runtime::enable_stream_iter();
    }
    if invocation.no_addons {
        crate::js_runtime::set_addons_disabled(vm);
    }
    if !capturing {
        crate::interpreters::record_startup(vm, invocation);
    }
    Ok(())
}

/// CPython's start-up of a subinterpreter after builtins are installed.
///
/// See docs/design/subinterpreters.md §8: the bytecode policy, `sys.executable` and friends, `site`
/// unless `-S`, `sys.path[0]`, then an empty `__main__` (loader `BuiltinImporter`). Unlike the
/// main interpreter's [`startup`], `faulthandler` and `tracemalloc` are not started.
///
/// A JS worker's interpreter ([`create_deferring_site`]) leaves `site` and `sys.path[0]` to its
/// first Python import, as a JS main does ([`SITE_PENDING`]).
///
/// # Errors
/// The exception of a failed step.
pub fn start_subinterpreter(vm: &mut VmThread) -> PyResult<()> {
    let flags = flags(vm);
    set_bytecode_policy(vm, &flags);
    let plan = vm.state(&STARTUP);
    let plan = Gc::<objects::tuple::Tuple>::downcast(plan);
    let sys = vm.sys_module();
    if let Some(plan) = plan
        && !sys.is_none()
    {
        let in_venv = !objects::tuple::item(plan, 2).is_none();
        for (name, index) in [
            ("executable", 0),
            ("_base_executable", 1),
            ("prefix", 2),
            ("exec_prefix", 2),
        ] {
            if index == 2 && !in_venv {
                continue;
            }
            let value = objects::tuple::item(plan, index);
            set_sys_attribute(vm, sys, name, value);
        }
    }
    if WORKER_SITE_DEFERRED.get() && !flags.no_site && !sys.is_none() {
        vm.set_state(&SITE_PENDING, Value::TRUE);
    } else {
        subinterpreter_site_and_path0(vm)?;
    }
    new_main(vm, MainSource::Interactive).map(drop)
}

/// The end of [`start_subinterpreter`]: `import site` unless `-S`, then the plan's
/// `sys.path[0]` entry.
fn subinterpreter_site_and_path0(vm: &mut VmThread) -> PyResult<()> {
    let flags = flags(vm);
    let sys = vm.sys_module();
    if !flags.no_site {
        let name = intern::intern_static(&mut vm.rt, "site")?;
        let level = Value::int(0).expect("zero");
        import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    }
    if let Some(plan) = Gc::<objects::tuple::Tuple>::downcast(vm.state(&STARTUP)) {
        let path0 = objects::tuple::item(plan, 3);
        if !path0.is_none() && !sys.is_none() {
            let key = intern::intern_static(&mut vm.rt, "path")?;
            let path = attribute::getattr(&mut vm.rt, sys, key)?;
            let key = intern::intern_static(&mut vm.rt, "insert")?;
            let insert = attribute::getattr(&mut vm.rt, path, key)?;
            let index = Value::int(0).expect("zero");
            call::call_value(vm, insert, &[index, path0], Value::NONE)?;
        }
    }
    Ok(())
}

thread_local! {
    /// True while this thread creates a JS worker's interpreter ([`create_deferring_site`]).
    static WORKER_SITE_DEFERRED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Runs `create`, which creates a subinterpreter on this thread (`_interpreters.create`), so
/// that the new interpreter's `site` and `sys.path[0]` wait for its first Python import
/// ([`SITE_PENDING`]): for a `node:worker_threads` worker, which runs a JS main.
pub fn create_deferring_site<R>(create: impl FnOnce() -> R) -> R {
    /// Restores the flag, also when `create` unwinds.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            WORKER_SITE_DEFERRED.set(self.0);
        }
    }
    let _restore = Restore(WORKER_SITE_DEFERRED.replace(true));
    create()
}

/// The end of a subinterpreter before it is freed (CPython's `Py_EndInterpreter`):
/// `threading._shutdown`, the exit hooks (`atexit`), the exit-time finalizers and a flush of the
/// standard streams.
pub fn finalize_subinterpreter(vm: &mut VmThread) {
    if vm.rt.is_pending() {
        vm.rt.clear_exception();
    }
    shutdown_threads(vm);
    vm.run_exit_hooks();
    vm.set_finalizing();
    vm.finalize_at_exit();
    vm.flush_std_streams();
}

/// The interpreter's flags ([`configure`]); all defaults when it was never configured.
pub fn flags(vm: &VmThread) -> Flags {
    let encoded = vm.state(&FLAGS);
    if encoded.is_int() {
        decode_flags(encoded.as_int())
    } else {
        Flags::default()
    }
}

/// The `-X` options dict (`sys._xoptions`); a new empty dict when [`configure`] never ran.
///
/// # Errors
/// Allocation failure.
pub fn xoptions(vm: &mut VmThread) -> PyResult<Value> {
    let options = vm.state(&XOPTIONS);
    if options.is_unbound() {
        let options = dict::new(&mut vm.rt)?;
        vm.set_state(&XOPTIONS, options);
        return Ok(options);
    }
    Ok(options)
}

/// Runs the program in `path` on `vm` and returns the process exit status ([`run`] with
/// [`Target::Script`]).
pub fn run_file(vm: &mut VmThread, path: &str) -> u8 {
    run(vm, &Target::Script(path.to_owned()))
}

// Unbound for embedders, false until the CLI actually enters a JS/TS main. A Python
// main importing JS (or running a JS main through `_x2`) still owns Python shutdown.
static JS_PROCESS_MAIN: StateKey = StateKey::new("program.js_process_main");

/// Runs a process-owned main. The second result requests immediate process termination
/// rather than dropping the interpreter after the caller stops its own services.
pub fn run_cli(vm: &mut VmThread, target: &Target) -> (u8, bool) {
    vm.set_state(&JS_PROCESS_MAIN, Value::FALSE);
    let status = run(vm, target);
    (status, vm.state(&JS_PROCESS_MAIN) == Value::TRUE)
}

/// Runs `target` on `vm` and returns the process exit status.
///
/// On every exit path the order is (CPython's `Py_FinalizeEx` as far as observable, probed
/// on 3.14.6): the program runs; Rust's stdout/stderr are flushed (`flush_io`); an uncaught
/// exception is reported (`SystemExit` decides the status); the exit hooks run
/// ([`VmThread::at_exit`]: `atexit` callbacks); `sys.is_finalizing()` becomes true; the
/// finalizers due at exit run ([`VmThread::finalize_at_exit`]: a collection and its queues,
/// then every registered object: `__del__`, file finalizers, suspended generators' cleanup,
/// never-awaited coroutine warnings; they may still print); the standard streams are flushed,
/// last ([`VmThread::flush_std_streams`]: the I/O layer's flush hook); the `--cache-stats`
/// report and the `--gc-stats` line are printed. Nothing after the program changes the
/// status.
///
/// After [`configure`] (the command line) the program is preceded by CPython's start-up
/// steps ([`startup`]: faulthandler, the installation's `sys` paths, `import site`,
/// `sys.path[0]`), the banner, and followed or replaced by interactive mode (see
/// [`base_repl`]); an embedded interpreter only runs `target`.
pub fn run(vm: &mut VmThread, target: &Target) -> u8 {
    let status = if vm.state(&STARTUP).is_unbound() {
        run_target(vm, target, false)
    } else {
        run_configured(vm, target)
    };
    // CPython 3.15's `make_pre_finalization_calls`: join the non-daemon threads, run the
    // `atexit` callbacks, join the threads those started; then threads other than this one
    // never run Python again (docs/design/threads.md §11.4).
    shutdown_threads(vm);
    vm.run_exit_hooks();
    shutdown_threads(vm);
    vm.gil().set_finalizing();
    vm.write_exit_profiles();
    vm.set_finalizing();
    if vm.state(&JS_PROCESS_MAIN) != Value::TRUE {
        vm.finalize_at_exit();
    } else if vm.config().jit_dump & crate::state::JIT_DUMP_TRACE != 0
        || vm.config().jit_perf != crate::state::JitPerf::Off
    {
        vm.drop_jit_engine();
    }
    vm.flush_std_streams();
    vm.print_cache_stats();
    vm.print_gc_stats();
    status
}

/// `threading._shutdown()` when `threading` was imported (CPython's
/// `wait_for_thread_shutdown`): waits for the non-daemon threads; an exception goes to
/// `sys.unraisablehook` as "Exception ignored on threading shutdown".
fn shutdown_threads(vm: &mut VmThread) {
    let joined: PyResult<()> = (|| {
        let Some(modules) = Gc::<Dict>::downcast(vm.modules()) else {
            return Ok(());
        };
        let name = intern::intern_static(&mut vm.rt, "threading")?;
        let Some(threading) = dict::lookup(&mut vm.rt, modules, name)? else {
            return Ok(());
        };
        let name = intern::intern_static(&mut vm.rt, "_shutdown")?;
        let Some(shutdown) = attribute::getattr_opt(&mut vm.rt, threading, name)? else {
            return Ok(());
        };
        vm.rt.call(shutdown, &[]).map(|_| ())
    })();
    if joined.is_err() {
        traceback::write_unraisable_message(
            vm,
            Value::NONE,
            "Exception ignored on threading shutdown",
        );
    }
}

/// Runs `target`; with `inspect` (`-i`) an uncaught exception, `SystemExit` included, is
/// reported through `sys.excepthook` instead of ending the program (CPython's
/// `_Py_HandleSystemExit` under `-i`).
fn run_target(vm: &mut VmThread, target: &Target, inspect: bool) -> u8 {
    match target {
        Target::Script(path) => run_script(vm, path, inspect),
        Target::Command(code) => run_command(vm, code, inspect),
        Target::Stdin => run_stdin(vm, inspect),
        Target::Module(name) => run_module(vm, name, inspect),
        Target::JsSource { filename, source } => finish(vm, inspect, |vm| {
            run_ts_main_code(vm, filename, |vm| {
                #[cfg(target_os = "emscripten")]
                {
                    // The virtual filesystem can outlive a browser run. The module name
                    // is synthetic, so never consult a file's cache for the editor text.
                    let unit = import::compile_js_snippet(vm, source, filename)?;
                    crate::code::load_owned(vm, unit)
                }
                #[cfg(not(target_os = "emscripten"))]
                {
                    // `-e` supplies its own bytes. An on-disk file with the synthetic name
                    // must neither override the snippet nor acquire an index for it.
                    let unit = import::compile_ts_text(vm, source, filename)?;
                    crate::code::load_owned(vm, unit)
                }
            })
        }),
    }
}

/// CPython's `pymain_run_python` after start-up: the banner (stderr, unless `-q`, only when
/// no code is given and stdin is interactive), then either interactive mode (`PYTHONSTARTUP`,
/// `sys.__interactivehook__`, the REPL) or the target, then interactive mode again under
/// `-i` or `PYTHONINSPECT`. Stdin is interactive when it is a terminal or `-i` was given.
fn run_configured(vm: &mut VmThread, target: &Target) -> u8 {
    // Start-up code (`site`, `os`, the encodings) runs once: no traces for it.
    crate::jit_api::set_recording_allowed(vm, false);
    let started = startup(vm, is_js_main(target));
    crate::jit_api::set_recording_allowed(vm, true);
    if let Err(status) = started {
        return status;
    }
    let flags = flags(vm);
    let stdin_terminal = io::stdin().is_terminal();
    let stdin_interactive = flags.interactive || stdin_terminal;
    let runs_code = !matches!(target, Target::Stdin);
    if !flags.quiet && !runs_code && stdin_interactive {
        print_banner(vm, !flags.no_site);
    }
    if !runs_code && stdin_interactive {
        if let Some(status) = run_startup_file(vm, &flags) {
            return status;
        }
        return interactive(vm, stdin_terminal, &flags);
    }
    let status = run_target(vm, target, flags.inspect);
    let inspect = flags.inspect || environment_flag(&flags, "PYTHONINSPECT");
    if inspect && stdin_interactive {
        if let Err(status) = finish_deferred_site(vm) {
            return status;
        }
        return interactive(vm, stdin_terminal, &flags);
    }
    status
}

/// Whether `target` is a `TypeScript`/`JavaScript` main ([`Target::JsSource`], or a script
/// whose name has a JS extension), whose `site` waits for its first Python import
/// ([`SITE_PENDING`]).
fn is_js_main(target: &Target) -> bool {
    match target {
        Target::JsSource { .. } => true,
        Target::Script(path) => is_ts_or_js_file(Path::new(path)),
        Target::Command(_) | Target::Stdin | Target::Module(_) => false,
    }
}

/// True while a JS main's `site` import and `sys.path[0]` entry are deferred ([`startup`]):
/// Bun has no `site`, so a JS program that never reaches Python does not pay for it. The
/// first import of a module that is neither built in nor one `site` imports before looking at
/// `sys.path` ([`crate::import`]), the first `py:` import of JS code outside the library
/// ([`crate::js_runtime`]), and the steps that run Python code (a `.pyc` or directory main,
/// interactive mode) run them first ([`ensure_site`]), in the order [`startup`] would have.
static SITE_PENDING: StateKey = StateKey::new("program.site_pending");

/// Whether a JS main's start-up still owes the `site` import ([`SITE_PENDING`]).
pub(crate) fn site_pending(vm: &VmThread) -> bool {
    vm.state(&SITE_PENDING) == Value::TRUE
}

/// Runs the deferred `site` import and `sys.path[0]` entry of a JS main ([`SITE_PENDING`]),
/// once, before something that can observe them. In the main interpreter a failure is fatal
/// as at start-up: it is reported and the process ends ([`exit_process`]); in a worker's
/// interpreter it is the exception, as `_interpreters.create` would have raised.
///
/// # Errors
/// A worker interpreter's failed `site` import or `sys.path` insertion.
pub(crate) fn ensure_site(vm: &mut VmThread) -> PyResult<()> {
    if !site_pending(vm) {
        return Ok(());
    }
    if !crate::interpreters::is_main(vm) {
        vm.set_state(&SITE_PENDING, Value::FALSE);
        crate::jit_api::set_recording_allowed(vm, false);
        let finished = subinterpreter_site_and_path0(vm);
        crate::jit_api::set_recording_allowed(vm, true);
        return finished;
    }
    if let Err(status) = finish_deferred_site(vm) {
        exit_process(vm, i32::from(status));
    }
    Ok(())
}

/// [`ensure_site`]'s steps: the status of a failure instead of exiting.
fn finish_deferred_site(vm: &mut VmThread) -> Result<(), u8> {
    if !site_pending(vm) {
        return Ok(());
    }
    vm.set_state(&SITE_PENDING, Value::FALSE);
    let plan = vm.state(&STARTUP);
    let plan = Gc::<objects::tuple::Tuple>::downcast(plan).expect("configure stored the plan");
    crate::jit_api::set_recording_allowed(vm, false);
    let finished = import_site_and_path0(vm, plan);
    crate::jit_api::set_recording_allowed(vm, true);
    finished
}

/// A `PYTHON*` or `X2_*` variable set to a non-empty value, unless `-E`/`-I`.
fn environment_flag(flags: &Flags, name: &str) -> bool {
    !flags.ignore_environment && env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// CPython's start-up after `sys` exists, before `__main__`: `faulthandler.enable()` for
/// [`Flags::fault_handler`]; the installation's `sys.executable`, `sys._base_executable` and,
/// in a virtual environment, `sys.prefix`/`sys.exec_prefix` ([`locate`]); `import site`
/// unless `-S` (the standard library's `site.py`: CPython's is frozen); then `sys.path[0]`.
/// For a JS main (`defer_site`) the last two wait for its first Python import
/// ([`SITE_PENDING`]).
///
/// # Errors
/// The exit status when faulthandler or `site` fails (the error is printed; CPython stops
/// with a fatal error).
fn startup(vm: &mut VmThread, defer_site: bool) -> Result<(), u8> {
    let plan = vm.state(&STARTUP);
    let plan = Gc::<objects::tuple::Tuple>::downcast(plan).expect("configure stored the plan");
    if vm.state(&THROUGH_SITE) != Value::TRUE {
        startup_head(vm, plan)?;
        if defer_site && !flags(vm).no_site && !vm.sys_module().is_none() {
            vm.set_state(&SITE_PENDING, Value::TRUE);
            return Ok(());
        }
        import_site(vm)?;
    }
    insert_path0(vm, plan)
}

/// Whether [`startup_through_site`] ran: an interpreter restored from a heap image of the
/// `Site` profile (ADR 0213) has it set, and its [`startup`] continues with `sys.path[0]`.
static THROUGH_SITE: StateKey = StateKey::new("program.through_site");

/// The start-up of [`startup`] up to and including `import site`, for a Python main: the
/// bytecode policy, faulthandler and tracemalloc when asked for, the installation's
/// `sys.executable` and friends, and `site` unless `-S`. A heap image of the `Site` profile
/// (ADR 0213) is captured right after it.
///
/// # Errors
/// As [`startup`].
pub fn startup_through_site(vm: &mut VmThread) -> Result<(), u8> {
    let plan = vm.state(&STARTUP);
    let plan = Gc::<objects::tuple::Tuple>::downcast(plan).expect("configure stored the plan");
    startup_head(vm, plan)?;
    import_site(vm)?;
    vm.set_state(&THROUGH_SITE, Value::TRUE);
    Ok(())
}

/// The start of [`startup`]: the bytecode policy, faulthandler and tracemalloc when asked
/// for, and the installation's `sys.executable`, `sys._base_executable` and venv prefixes
/// from `plan`.
///
/// # Errors
/// As [`startup`].
fn startup_head(vm: &mut VmThread, plan: Gc<objects::tuple::Tuple>) -> Result<(), u8> {
    let flags = flags(vm);
    set_bytecode_policy(vm, &flags);
    if flags.fault_handler {
        let enabled = (|| {
            let name = intern::intern_static(&mut vm.rt, "faulthandler")?;
            let level = Value::int(0).expect("zero");
            let module =
                import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
            let key = intern::intern_static(&mut vm.rt, "enable")?;
            let enable = attribute::getattr(&mut vm.rt, module, key)?;
            call::call_value(vm, enable, &[], Value::NONE).map(drop)
        })();
        if enabled.is_err() {
            return Err(uncaught(vm));
        }
    }
    let frames = objects::tuple::item(plan, 4);
    if frames.as_int() > 0 {
        let started = (|| {
            let name = intern::intern_static(&mut vm.rt, "_tracemalloc")?;
            let level = Value::int(0).expect("zero");
            let module =
                import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
            let key = intern::intern_static(&mut vm.rt, "start")?;
            let start = attribute::getattr(&mut vm.rt, module, key)?;
            call::call_value(vm, start, &[frames], Value::NONE).map(drop)
        })();
        if started.is_err() {
            let exception = vm.rt.take_exception();
            eprintln!("Fatal Python error: init_interp_main: can't start tracemalloc");
            eprintln!("Python runtime state: core initialized");
            eprint!("{}", traceback::format_exception_only(vm, exception));
            return Err(1);
        }
    }
    let sys = vm.sys_module();
    if !sys.is_none() {
        let in_venv = !objects::tuple::item(plan, 2).is_none();
        for (name, index) in [
            ("executable", 0),
            ("_base_executable", 1),
            ("prefix", 2),
            ("exec_prefix", 2),
        ] {
            if index == 2 && !in_venv {
                continue;
            }
            let value = objects::tuple::item(plan, index);
            set_sys_attribute(vm, sys, name, value);
        }
    }
    Ok(())
}

/// The end of [`startup`]: `import site` unless `-S`, then the `plan`'s `sys.path[0]` entry.
///
/// # Errors
/// The exit status when either fails (the error is printed).
fn import_site_and_path0(vm: &mut VmThread, plan: Gc<objects::tuple::Tuple>) -> Result<(), u8> {
    import_site(vm)?;
    insert_path0(vm, plan)
}

/// `import site` unless `-S`.
///
/// # Errors
/// The exit status when the import fails (the error is printed).
fn import_site(vm: &mut VmThread) -> Result<(), u8> {
    if flags(vm).no_site {
        return Ok(());
    }
    let imported = (|| {
        let name = intern::intern_static(&mut vm.rt, "site")?;
        let level = Value::int(0).expect("zero");
        import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)
    })();
    if imported.is_err() {
        let exception = vm.rt.take_exception();
        eprintln!("Fatal Python error: init_import_site: Failed to import the site module");
        eprintln!("Python runtime state: initialized");
        eprint!("{}", traceback::format_exception(vm, exception));
        return Err(1);
    }
    Ok(())
}

/// The `plan`'s `sys.path[0]` entry, if any.
///
/// # Errors
/// The exit status when the insertion fails (the error is printed).
fn insert_path0(vm: &mut VmThread, plan: Gc<objects::tuple::Tuple>) -> Result<(), u8> {
    let sys = vm.sys_module();
    let path0 = objects::tuple::item(plan, 3);
    if !path0.is_none() && !sys.is_none() {
        let inserted = (|| {
            let key = intern::intern_static(&mut vm.rt, "path")?;
            let path = attribute::getattr(&mut vm.rt, sys, key)?;
            let key = intern::intern_static(&mut vm.rt, "insert")?;
            let insert = attribute::getattr(&mut vm.rt, path, key)?;
            let index = Value::int(0).expect("zero");
            call::call_value(vm, insert, &[index, path0], Value::NONE).map(drop)
        })();
        if inserted.is_err() {
            return Err(uncaught(vm));
        }
    }
    Ok(())
}

/// `sys.dont_write_bytecode` (`-B`, `PYTHONDONTWRITEBYTECODE`; it gates the code cache's
/// writes) and `sys.pycache_prefix` (`-X pycache_prefix=PATH`, else `PYTHONPYCACHEPREFIX`
/// unless `-E`; kept as given, and `-X pycache_prefix` without a path disables it), as
/// CPython's start-up sets them.
fn set_bytecode_policy(vm: &mut VmThread, flags: &Flags) {
    let sys = vm.sys_module();
    if sys.is_none() {
        return;
    }
    set_sys_attribute(
        vm,
        sys,
        "dont_write_bytecode",
        Value::from_bool(flags.dont_write_bytecode),
    );
    // `Some(None)`: the option is given without a path (`-X pycache_prefix` or `=`).
    let option = Gc::<Dict>::downcast(vm.state(&XOPTIONS)).and_then(|options| {
        let key = intern::intern_static(&mut vm.rt, "pycache_prefix").ok()?;
        let value = dict::lookup(&mut vm.rt, options, key).ok()??;
        Some(
            Gc::<Str>::downcast(value)
                .map(|text| text.to_string())
                .filter(|text| !text.is_empty()),
        )
    });
    vm.rt.clear_exception();
    let prefix = option.unwrap_or_else(|| {
        (!flags.ignore_environment)
            .then(|| env::var("PYTHONPYCACHEPREFIX").ok())
            .flatten()
            .filter(|prefix| !prefix.is_empty())
    });
    let Some(prefix) = prefix else {
        return;
    };
    if let Ok(value) = string::from_str(&mut vm.rt, &prefix) {
        set_sys_attribute(vm, sys, "pycache_prefix", value);
    } else {
        vm.rt.clear_exception();
    }
}

/// Where the interpreter was started from (CPython's `getpath` for x2's layout).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installation {
    /// `sys.executable`: `argv[0]` made absolute when it contains `/`, else the first
    /// executable `PATH` entry of that name, else the running binary; symlinks are not
    /// resolved.
    pub executable: String,
    /// `sys._base_executable`: in a virtual environment the `realpath` of the executable (or
    /// `home/<name>` when that is no symlink), else `executable`.
    pub base_executable: String,
    /// `sys.prefix` and `sys.exec_prefix` in a virtual environment: the directory holding a
    /// `pyvenv.cfg` with a `home` key, next to the executable or one level up. `None` keeps
    /// the base prefix (the directory two levels above the standard library).
    pub venv_prefix: Option<String>,
}

/// Locates the installation for `program` (`argv[0]`), the current directory `cwd`, the
/// `PATH` value and the running binary, as CPython 3.14's `getpath` does.
pub fn locate(
    program: &str,
    cwd: &Path,
    path_variable: Option<&str>,
    current_exe: Option<&Path>,
) -> Installation {
    let executable = executable_path(program, cwd, path_variable, current_exe);
    let executable_dir = Path::new(&executable)
        .parent()
        .map_or_default(Path::to_path_buf);
    let candidates = [
        Some(executable_dir.clone()),
        executable_dir.parent().map(Path::to_path_buf),
    ];
    for directory in candidates.into_iter().flatten() {
        let Ok(config) = fs::read_to_string(directory.join("pyvenv.cfg")) else {
            continue;
        };
        let Some(home) = pyvenv_value(&config, "home") else {
            break;
        };
        let real = fs::canonicalize(&executable)
            .map(|path| path.to_string_lossy().into_owned())
            .ok()
            .filter(|real| *real != executable);
        let base_executable = real.unwrap_or_else(|| {
            let name = Path::new(&executable)
                .file_name()
                .map_or_default(|name| name.to_string_lossy().into_owned());
            let in_home = Path::new(&home).join(&name);
            if in_home.is_file() {
                return in_home.to_string_lossy().into_owned();
            }
            // A copied binary named otherwise than its base (`venv --copies` of `x2` makes
            // `bin/python`): the base executable `venv` recorded.
            if let Some(recorded) =
                pyvenv_value(&config, "executable").filter(|recorded| Path::new(recorded).is_file())
            {
                return recorded;
            }
            ["python3", "python3.15"]
                .into_iter()
                .filter(|candidate| *candidate != name)
                .map(|candidate| Path::new(&home).join(candidate))
                .find(|candidate| candidate.is_file())
                .unwrap_or(in_home)
                .to_string_lossy()
                .into_owned()
        });
        return Installation {
            executable,
            base_executable,
            venv_prefix: Some(directory.to_string_lossy().into_owned()),
        };
    }
    Installation {
        base_executable: executable.clone(),
        executable,
        venv_prefix: None,
    }
}

/// `sys.executable` for `program` (`argv[0]`): made absolute when it contains `/`, else the
/// first executable `PATH` entry of that name, else the running binary.
fn executable_path(
    program: &str,
    cwd: &Path,
    path_variable: Option<&str>,
    current_exe: Option<&Path>,
) -> String {
    if program.contains('/') {
        absolute_path(program, cwd)
    } else {
        path_variable
            .into_iter()
            .flat_map(|value| value.split(':'))
            .filter(|_| !program.is_empty())
            .map(|directory| absolute_path(&format!("{directory}/{program}"), cwd))
            .find(|candidate| is_executable_file(Path::new(candidate)))
            .or_else(|| current_exe.map(|path| path.to_string_lossy().into_owned()))
            .unwrap_or_default()
    }
}

/// A `._pth` file next to the executable (as invoked, then its `realpath`), as CPython's
/// `getpath` looks for it: `(its directory, its text)`.
fn underpth_file(cwd: Option<&Path>) -> Option<(PathBuf, String)> {
    let program = env::args_os()
        .next()
        .map_or_default(|program| program.to_string_lossy().into_owned());
    let path_variable = env::var("PATH").ok();
    let executable = executable_path(
        &program,
        cwd.unwrap_or_else(|| Path::new("/")),
        path_variable.as_deref(),
        running_executable(),
    );
    let real = if running_executable() == Some(Path::new(&executable)) {
        real_executable().map(Path::to_path_buf)
    } else {
        fs::canonicalize(&executable).ok()
    }
    .filter(|real| real.as_os_str() != executable.as_str());
    [Some(PathBuf::from(&executable)), real]
        .into_iter()
        .flatten()
        .find_map(|path| {
            let mut file = path.into_os_string();
            file.push("._pth");
            let file = PathBuf::from(file);
            let text = fs::read_to_string(&file).ok()?;
            Some((file.parent()?.to_path_buf(), text))
        })
}

/// `sys.path` from a `._pth` file's `text` in `directory`, and whether it asks for `site`:
/// comments and blank lines are skipped, other lines are paths relative to `directory`.
fn underpth_path(directory: &Path, text: &str) -> (Vec<String>, bool) {
    let mut site = false;
    let mut entries = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line == "import site" {
            site = true;
        } else if line.starts_with("import ") {
            eprintln!("unsupported 'import' line in ._pth file");
        } else {
            entries.push(absolute_path(line, directory));
        }
    }
    (entries, site)
}

/// The value of `key` in a `pyvenv.cfg` text (keys compare case-insensitively).
fn pyvenv_value(config: &str, key: &str) -> Option<String> {
    config.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case(key)
            .then(|| value.trim().to_owned())
    })
}

/// Where the tree that built the running executable keeps what x2 reads from it at run time.
///
/// The executable records it from its compile-time environment ([`set_build_tree`]) before
/// starting an interpreter; test binaries record none. Cargo rebuilds nothing when a target
/// directory moves to another checkout, so a compiled-in path names the tree that last compiled
/// its crate: kept in the executable's crate, which every change recompiles, it is current after
/// the first build of a change there. A library crate or a build script's output would keep the
/// old tree's path far longer.
#[derive(Debug)]
pub struct BuildTree {
    /// The workspace root: `capi/include` for `sysconfig` outside an [`Install`].
    pub checkout: PathBuf,
    /// The Cargo profile directory the executable was built in (`target/release`).
    pub profile: PathBuf,
}

impl BuildTree {
    /// The C modules this build produced: `<profile>/lib-dynload`, where `vm`'s build script
    /// publishes them, else the newest `lib-dynload` it built them into, in its `OUT_DIR`
    /// (`<profile>/build/vm/<hash>/out`, or `build/vm-<hash>/out` in Cargo's older layout).
    /// Publishing is a side effect: a build cache that replays the script's output (kache)
    /// restores only `OUT_DIR`, and Cargo does not rerun the script to replace a deleted copy.
    #[cfg(not(target_os = "emscripten"))]
    fn dynload(&self) -> Option<PathBuf> {
        let published = self.profile.join("lib-dynload");
        if published.is_dir() {
            return Some(published);
        }
        // The build that compiled this very crate put them in its `OUT_DIR`: one `stat`
        // instead of listing `<profile>/build`. A path compiled in by another tree (a moved
        // target directory) is not this tree's and falls back to the search.
        let own = Path::new(env!("OUT_DIR")).join("lib-dynload");
        if own.starts_with(&self.profile) && own.is_dir() {
            return Some(own);
        }
        let mut units = Vec::new();
        for entry in fs::read_dir(self.profile.join("build")).ok()?.flatten() {
            let name = entry.file_name();
            if name == "vm" {
                let hashes = fs::read_dir(entry.path()).into_iter().flatten().flatten();
                units.extend(hashes.map(|unit| unit.path()));
            } else if name.to_string_lossy().starts_with("vm-") {
                units.push(entry.path());
            }
        }
        units
            .into_iter()
            .map(|unit| unit.join("out").join("lib-dynload"))
            .filter_map(|directory| {
                let modified = fs::metadata(&directory)
                    .ok()
                    .filter(fs::Metadata::is_dir)?
                    .modified()
                    .ok()?;
                Some((modified, directory))
            })
            .max()
            .map(|(_, directory)| directory)
    }
}

static BUILD_TREE: std::sync::OnceLock<BuildTree> = std::sync::OnceLock::new();

/// Records the running executable's build tree; calls after the first are ignored.
pub fn set_build_tree(tree: BuildTree) {
    let _ = BUILD_TREE.set(tree);
}

/// The build tree the executable recorded, if any.
pub fn build_tree() -> Option<&'static BuildTree> {
    BUILD_TREE.get()
}

/// The directory of x2's C-built standard-library modules, the last entry of `sys.path`.
///
/// They are `_ssl`, `readline`, `_decimal` and the like. Found relative to the running binary first, so an
/// installation copied away from the build tree keeps them.
///
/// A Cargo executable in its checkout uses its build tree, which may have a separate build
/// directory. Relocated executables look beside themselves first, then in their build tree.
#[cfg(not(target_os = "emscripten"))]
pub fn dynload_directory() -> Option<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if crate::standalone::library().is_some() { return None; }
    let bases = executable_bases();
    let tree = build_tree();
    if let Some(tree) = tree
        && bases.iter().any(|base| {
            base.starts_with(&tree.checkout) && base.file_name() == tree.profile.file_name()
        })
        && let Some(directory) = tree.dynload()
    {
        return Some(directory);
    }
    bases.iter()
        .flat_map(|base| {
            [
                Some(base.join("lib-dynload")),
                base.parent().map(Install::dynload_in),
            ]
        })
        .flatten()
        .find(|candidate| candidate.is_dir())
        .or_else(|| tree.and_then(BuildTree::dynload))
}

/// Browser builds do not load native extension modules.
#[cfg(target_os = "emscripten")]
pub fn dynload_directory() -> Option<PathBuf> {
    None
}

/// The directories x2 looks for its run-time files relative to, computed once: the running
/// binary's directory with symlinks resolved, then, when that directory or its parent holds a
/// `pyvenv.cfg` (a virtual environment made with `--copies`), its `home`.
fn executable_bases() -> &'static [PathBuf] {
    static BASES: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
        let Some(real) = real_executable().or_else(running_executable) else {
            return Vec::new();
        };
        let Some(directory) = real.parent() else {
            return Vec::new();
        };
        let mut bases = vec![directory.to_path_buf()];
        for venv in [Some(directory), directory.parent()].into_iter().flatten() {
            if let Ok(config) = fs::read_to_string(venv.join("pyvenv.cfg")) {
                bases.extend(pyvenv_value(&config, "home").map(PathBuf::from));
                break;
            }
        }
        bases
    });
    &BASES
}

/// The running binary (`env::current_exe`), read once per process: start-up asks for it in
/// several places, and it cannot change while the process runs.
fn running_executable() -> Option<&'static Path> {
    static EXECUTABLE: LazyLock<Option<PathBuf>> = LazyLock::new(|| env::current_exe().ok());
    EXECUTABLE.as_deref()
}

/// The `realpath` of the running binary ([`running_executable`] with symlinks resolved),
/// computed once per process.
pub fn real_executable() -> Option<&'static Path> {
    static REAL: LazyLock<Option<PathBuf>> =
        LazyLock::new(|| running_executable().and_then(|path| fs::canonicalize(path).ok()));
    REAL.as_deref()
}

/// A relocatable installation `cargo x dist` assembled (ADR 0176):
///
/// ```text
/// <prefix>/bin/x2                       the executable (and its python3… links)
/// <prefix>/lib/python3.15/               a copy of the pinned standard library
/// <prefix>/lib/x2/lib-dynload/      x2's C standard-library modules
/// <prefix>/lib/x2/bootstrap-digest  the landmark (see below)
/// <prefix>/include/python3.15/           x2's C API headers
/// ```
///
/// The landmark file proves that a directory is such an installation; its text is the
/// [`bootstrap digest`](Self::bootstrap_digest) of the copied standard library.
#[derive(Debug, PartialEq, Eq)]
pub struct Install {
    /// The installation's root, `sys.base_prefix`.
    pub prefix: PathBuf,
    /// The digest the landmark records: `vm`'s build script's digest of the importlib
    /// bootstrap sources (`crates/vm/bootstrap_digest.rs`) of the copied standard library.
    pub bootstrap_digest: String,
}

impl Install {
    /// The landmark below an installation's prefix.
    pub const LANDMARK: &'static str = "lib/x2/bootstrap-digest";

    /// The installation whose landmark is below `prefix`, if any.
    pub fn at(prefix: &Path) -> Option<Self> {
        let text = fs::read_to_string(prefix.join(Self::LANDMARK)).ok()?;
        Some(Self {
            prefix: prefix.to_path_buf(),
            bootstrap_digest: text.trim().to_owned(),
        })
    }

    /// The first installation among the parents of `bases`.
    pub fn find(bases: &[PathBuf]) -> Option<Self> {
        bases
            .iter()
            .find_map(|base| base.parent().and_then(Self::at))
    }

    /// The standard library: `<prefix>/lib/python3.15`.
    pub fn stdlib(&self) -> PathBuf {
        self.prefix.join("lib").join("python3.15")
    }

    /// The C API headers: `<prefix>/include/python3.15`.
    pub fn include(&self) -> PathBuf {
        self.prefix.join("include").join("python3.15")
    }

    /// x2's C standard-library modules below `prefix`: `<prefix>/lib/x2/lib-dynload`.
    #[cfg(not(target_os = "emscripten"))]
    fn dynload_in(prefix: &Path) -> PathBuf {
        prefix.join("lib").join("x2").join("lib-dynload")
    }
}

/// The installation the running binary belongs to (directly, through symlinks, or as a
/// `--copies` virtual environment's `home`), found once from the [`executable_bases`]; `None`
/// for a binary in the build tree.
pub fn install() -> Option<&'static Install> {
    static INSTALL: LazyLock<Option<Install>> = LazyLock::new(|| Install::find(executable_bases()));
    INSTALL.as_ref()
}

/// True for a regular file with an execute bit.
#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// The interactive banner on stderr: `Python <sys.version> on <sys.platform>` and, when `site`
/// was imported, the `Type "help", ...` line.
fn print_banner(vm: &mut VmThread, site: bool) {
    let sys = vm.sys_module();
    let platform = if sys.is_none() {
        None
    } else {
        sys_attribute(vm, sys, "platform")
    };
    let platform = platform.map_or_else(String::new, text_value);
    eprintln!("Python {VERSION} on {platform}");
    if site {
        eprintln!("Type \"help\", \"copyright\", \"credits\" or \"license\" for more information.");
    }
}

/// The text of a `str`, empty for anything else.
fn text_value(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(String::new, |text| text.to_string())
}

/// CPython's `pymain_run_startup`: runs `PYTHONSTARTUP` (unless `-E`) in `__main__` as a
/// file, with `__file__` set while it runs; errors are printed. `Some(status)` when it raised
/// `SystemExit`.
fn run_startup_file(vm: &mut VmThread, flags: &Flags) -> Option<u8> {
    if flags.ignore_environment {
        return None;
    }
    let path = env::var_os("PYTHONSTARTUP")
        .filter(|path| !path.is_empty())?
        .to_string_lossy()
        .into_owned();
    let audited = string::from_str(&mut vm.rt, &path)
        .and_then(|value| vm.audit("cpython.run_startup", &[value]));
    if audited.is_err() {
        return print_error(vm);
    }
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("Could not open PYTHONSTARTUP");
            let _ = import::os_error(&mut vm.rt, error, Path::new(&path));
            return print_error(vm);
        }
    };
    let outcome = (|| {
        let options = source::compile_options(vm);
        let unit = source::compile_file(vm, &raw, &path, &options)?;
        let code = crate::code::load_owned(vm, unit)?;
        let namespace = main_namespace(vm)?;
        let globals = namespace.value(&vm.rt);
        let file_key = vm.rt.name(Name::File);
        let set_file = dict::lookup(&mut vm.rt, namespace, file_key)?.is_none();
        if set_file {
            let file = string::from_str(&mut vm.rt, &path)?;
            dict::setitem(&mut vm.rt, namespace, file_key, file)?;
        }
        let builtins = vm.builtins();
        let function = function::new(vm, code, globals, builtins)?;
        let result = call::run_with_locals(vm, function, globals).map(drop);
        if set_file {
            let pending = vm.rt.take_exception();
            let file_key = vm.rt.name(Name::File);
            if dict::delitem(&mut vm.rt, namespace, file_key).is_err() {
                vm.rt.clear_exception();
            }
            if !pending.is_none() {
                let _ = vm.rt.raise_value(pending);
            }
        }
        result
    })();
    match outcome {
        Ok(()) => None,
        Err(_) => print_error(vm),
    }
}

/// CPython's `pymain_run_interactive_hook`: calls `sys.__interactivehook__()` when it
/// exists (audit event `cpython.run_interactivehook`); a failure prints `Failed calling
/// sys.__interactivehook__` and the error. `Some(status)` for `SystemExit`.
fn interactive_hook(vm: &mut VmThread) -> Option<u8> {
    let sys = vm.sys_module();
    if sys.is_none() {
        return None;
    }
    let hook = sys_attribute(vm, sys, "__interactivehook__")?;
    let called = vm
        .audit("cpython.run_interactivehook", &[hook])
        .and_then(|()| call::call_value(vm, hook, &[], Value::NONE).map(drop));
    if called.is_err() {
        eprintln!("Failed calling sys.__interactivehook__");
        return print_error(vm);
    }
    None
}

/// Interactive mode: `sys.__interactivehook__` ([`interactive_hook`]), then the stdlib's
/// `_pyrepl` on a terminal (unless `PYTHON_BASIC_REPL`), else [`base_repl`]; returns the
/// exit status (0, or a `SystemExit`'s). When `_pyrepl.main` cannot be imported the basic
/// loop runs instead (CPython reports `Could not import _pyrepl.main` and exits).
///
/// `__main__` is created first when missing (CPython creates it at start-up): the hook
/// (`site.register_readline`) and `_pyrepl` import `rlcompleter`, whose `import __main__`
/// would otherwise fail and leave `_pyrepl.main.CAN_USE_PYREPL` false for the session.
fn interactive(vm: &mut VmThread, stdin_terminal: bool, flags: &Flags) -> u8 {
    if main_namespace(vm).is_err() {
        return uncaught(vm);
    }
    if let Some(status) = interactive_hook(vm) {
        return status;
    }
    let result = if stdin_terminal && !environment_flag(flags, "PYTHON_BASIC_REPL") {
        start_pyrepl(vm)
    } else {
        base_repl(vm)
    };
    match result {
        Ok(()) => 0,
        Err(_) => uncaught(vm),
    }
}

/// CPython's `pymain_start_pyrepl`: `_pyrepl.main.interactive_console(mainmodule=__main__,
/// pythonstartup=False)`, falling back to [`base_repl`] when `_pyrepl.main` cannot be
/// imported. [`interactive`] has created `__main__`.
fn start_pyrepl(vm: &mut VmThread) -> PyResult<()> {
    let console = (|| {
        let name = intern::intern_static(&mut vm.rt, "_pyrepl.main")?;
        let attribute_name = intern::intern_static(&mut vm.rt, "interactive_console")?;
        let fromlist = objects::tuple::from_slice(&mut vm.rt, &[attribute_name])?;
        let level = Value::int(0).expect("zero");
        let module = import::import_name(vm, name, Value::NONE, Value::NONE, fromlist, level)?;
        attribute::getattr(&mut vm.rt, module, attribute_name)
    })();
    let Ok(console) = console else {
        vm.rt.clear_exception();
        return base_repl(vm);
    };
    let modules = Gc::<Dict>::exact(vm.modules())
        .ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys.modules"))?;
    let key = intern::intern_static(&mut vm.rt, "__main__")?;
    let main = dict::lookup(&mut vm.rt, modules, key)?.unwrap_or(Value::NONE);
    let names = [
        intern::intern_static(&mut vm.rt, "mainmodule")?,
        intern::intern_static(&mut vm.rt, "pythonstartup")?,
    ];
    let names = objects::tuple::from_slice(&mut vm.rt, &names)?;
    call::call_value(vm, console, &[main, Value::FALSE], names).map(drop)
}

/// `__main__`'s namespace, creating the interactive `__main__` when there is none.
fn main_namespace(vm: &mut VmThread) -> PyResult<Gc<Dict>> {
    if let Some(modules) = Gc::<Dict>::exact(vm.modules()) {
        let key = intern::intern_static(&mut vm.rt, "__main__")?;
        if let Some(main) = dict::lookup(&mut vm.rt, modules, key)? {
            let key = vm.rt.name(Name::Dict);
            let namespace = attribute::getattr(&mut vm.rt, main, key)?;
            return Gc::<Dict>::downcast(namespace).ok_or_else(|| {
                vm.rt
                    .raise(Exc::TypeError, "__main__.__dict__ is not a dict")
            });
        }
    }
    new_main(vm, MainSource::Interactive)
}

/// One line read for the interactive loop.
enum Line {
    /// The line, without its newline.
    Text(String),
    /// The last line of the input, which has no newline: CPython's tokenizer asks for more
    /// (showing `sys.ps2`) before the end of input completes it.
    Partial(String),
    /// Ctrl-C while waiting for input.
    Interrupt,
    /// End of input.
    Eof,
}

/// The basic interactive loop (CPython's `PyRun_InteractiveLoop`, `sys._baserepl()`).
///
/// `sys.ps1`/`sys.ps2` default to `'>>> '`/`'... '` and are read through `str()` before
/// every prompt, which goes to stderr after `sys.stdout` is flushed; lines come from
/// `sys.stdin.readline()`. Lines accumulate until they form a complete statement, decided as
/// `codeop` does ([`source::input_state`]: complete, or more input needed when the text
/// plus a newline still parses or still needs more); a statement compiles in `single` mode
/// as `<stdin>` (expression values go to `sys.displayhook`, which binds `_`), its source is
/// registered with `linecache`, and it runs in `__main__`. Errors are printed through
/// `sys.excepthook` (setting `sys.last_exc`, ...) and the loop goes on; Ctrl-C at a prompt
/// prints `KeyboardInterrupt` and drops the pending lines; end of input prints a newline,
/// runs pending lines as if a blank line followed, and returns.
///
/// # Errors
/// A `SystemExit` raised by a statement (pending, for the caller to turn into the status).
pub fn base_repl(vm: &mut VmThread) -> PyResult<()> {
    let sys = vm.sys_module();
    if !sys.is_none() {
        for (name, default) in [("ps1", ">>> "), ("ps2", "... ")] {
            if sys_attribute(vm, sys, name).is_none() {
                let value = string::from_str(&mut vm.rt, default)?;
                set_sys_attribute(vm, sys, name, value);
            }
        }
    }
    let mut pending: Option<String> = None;
    loop {
        let prompt = prompt_text(vm, if pending.is_some() { "ps2" } else { "ps1" });
        let line = match read_line(vm, &prompt) {
            Line::Text(line) => line,
            Line::Partial(line) => {
                pending = Some(match pending.take() {
                    Some(previous) => format!("{previous}\n{line}"),
                    None => line,
                });
                continue;
            }
            Line::Interrupt => {
                eprint!("\nKeyboardInterrupt\n");
                pending = None;
                continue;
            }
            Line::Eof => {
                eprintln!();
                let Some(source) = pending.take() else {
                    return Ok(());
                };
                let source = format!("{source}\n");
                execute_statement(vm, &source, &source)?;
                continue;
            }
        };
        let source = match pending.take() {
            Some(previous) => format!("{previous}\n{line}"),
            None => line,
        };
        if statement_needs_more(&source) {
            pending = Some(source);
        } else {
            execute_statement(vm, &source, &format!("{source}\n"))?;
        }
    }
}

/// `codeop._maybe_compile`'s decision: blank or comment-only input is complete; otherwise
/// input that does not parse needs more lines when it parses, or still needs more, once a
/// newline is added.
fn statement_needs_more(source: &str) -> bool {
    let interactive = frontend::ast::Mode::Interactive;
    if is_blank(source)
        || source::input_state(source, interactive, true) == source::InputState::Parses
    {
        return false;
    }
    source::input_state(&format!("{source}\n"), interactive, true) != source::InputState::Invalid
}

/// True when every line is empty, whitespace or a comment.
fn is_blank(source: &str) -> bool {
    source.split('\n').all(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with('#')
    })
}

/// Compiles and runs one interactive statement in `__main__`; errors other than
/// `SystemExit` are printed. `read` is the text the loop read for it, every line with its
/// newline, which `linecache` keeps for the statement's code.
fn execute_statement(vm: &mut VmThread, source: &str, read: &str) -> PyResult<()> {
    if is_blank(source) {
        return Ok(());
    }
    let outcome = (|| {
        let options = source::compile_options(vm);
        let unit = source::compile_interactive(vm, source, "<stdin>", &options)?;
        let code = crate::code::load_owned(vm, unit)?;
        let code_value = code.value(&vm.rt);
        register_source(vm, code_value, read, "<stdin>")?;
        let namespace = main_namespace(vm)?;
        let globals = namespace.value(&vm.rt);
        let builtins = vm.builtins();
        let function = function::new(vm, code, globals, builtins)?;
        vm.audit("exec", &[code_value])?;
        call::run_with_locals(vm, function, globals).map(drop)
    })();
    // Taken before flushing: flushing the streams runs Python and clears what is pending.
    let exception = if outcome.is_ok() {
        Value::NONE
    } else {
        vm.rt.take_exception()
    };
    let _ = io::stdout().flush();
    vm.flush_std_streams();
    if outcome.is_ok() {
        return Ok(());
    }
    if is_system_exit(&vm.rt, exception) {
        return Err(vm.rt.raise_value(exception));
    }
    let status = print_exception(vm, exception);
    vm.flush_std_streams();
    match status {
        Some(status) => Err(raise_exit(vm, status)),
        None => Ok(()),
    }
}

/// Raises `SystemExit(status)` (a `sys.excepthook` that raised `SystemExit` ends the loop).
fn raise_exit(vm: &mut VmThread, status: u8) -> objects::Raised {
    let class = vm.rt.ty(BuiltinType::SystemExit);
    let code = Value::int(i64::from(status)).expect("small status");
    match objects::exceptions::materialize(&mut vm.rt, class, objects::ErrArg::Value(code)) {
        Ok(exception) => vm.rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// `str(sys.<name>)`, empty when missing or when `str()` fails.
fn prompt_text(vm: &mut VmThread, name: &'static str) -> String {
    let sys = vm.sys_module();
    if sys.is_none() {
        return String::new();
    }
    let Some(prompt) = sys_attribute(vm, sys, name) else {
        return String::new();
    };
    if let Ok(text) = repr::to_str(&mut vm.rt, prompt) {
        text_value(text)
    } else {
        vm.rt.clear_exception();
        String::new()
    }
}

/// A line editor for the basic interactive loop, as CPython's tokenizer reads a terminal
/// through `PyOS_Readline`.
///
/// `None` when no editor applies (the loop reads `sys.stdin`),
/// otherwise the line's bytes with their terminator (empty at end of input) or the exception
/// that interrupted the read.
pub type LineEditor = fn(&mut VmThread, &str) -> Option<PyResult<Vec<u8>>>;

/// The [`LineEditor`] the builtins crate installs at start-up (the `readline` module's).
pub static LINE_EDITOR: std::sync::OnceLock<LineEditor> = std::sync::OnceLock::new();

/// CPython's start-up `setlocale(LC_CTYPE, "")` for one interpreter, done once there: the
/// builtins crate, which owns `setlocale`, installs it. Start-up leaves `LC_CTYPE` alone;
/// [`ensure_ctype_locale`] runs this before the first thing that depends on the C locale
/// (`_locale`, the locale encoding, `time.strftime`, loading native code: C extensions,
/// `ctypes`, Node-API addons, `bun:ffi`).
pub static CTYPE_LOCALE: std::sync::OnceLock<fn(&mut VmThread)> = std::sync::OnceLock::new();

/// Writes UTF-8 bytes straight to the descriptor under a Python text stream (`sys.stdout` or
/// `sys.stderr`), after whatever the stream holds, so JavaScript's console and
/// `process.stdout`/`process.stderr` reach the descriptor before they return, as Node's do,
/// in one `write(2)` per call. `None` declines a stream it cannot bypass (a replaced or
/// subclassed stream, another encoding, newline translation), which the caller then writes
/// through. The builtins crate, which owns `_io`, installs it.
pub type StdioWrite = fn(&mut objects::Rt, abi::Value, &[u8]) -> Option<objects::PyResult<()>>;

/// The installed [`StdioWrite`].
pub static STDIO_WRITE: std::sync::OnceLock<StdioWrite> = std::sync::OnceLock::new();

/// Sets `LC_CTYPE` from the environment for `vm`'s interpreter unless that was done
/// ([`CTYPE_LOCALE`]).
pub fn ensure_ctype_locale(vm: &mut VmThread) {
    if let Some(set) = CTYPE_LOCALE.get() {
        set(vm);
    }
}

/// Reads one line through [`LINE_EDITOR`] when it applies (the editor shows `prompt`);
/// otherwise prints `prompt` to stderr (after flushing the Python streams) and reads one line
/// from `sys.stdin.readline()`.
fn read_line(vm: &mut VmThread, prompt: &str) -> Line {
    vm.flush_std_streams();
    let _ = io::stdout().flush();
    if let Some(editor) = LINE_EDITOR.get()
        && let Some(line) = editor(vm, prompt)
    {
        return match line {
            Ok(bytes) if bytes.is_empty() => Line::Eof,
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                line_of(&text)
            }
            Err(_) if vm.rt.catch(Exc::KeyboardInterrupt) => Line::Interrupt,
            Err(_) => {
                let exception = vm.rt.take_exception();
                let _ = print_exception(vm, exception);
                Line::Eof
            }
        };
    }
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    let sys = vm.sys_module();
    if sys.is_none() {
        return Line::Eof;
    }
    let Some(stdin) = sys_attribute(vm, sys, "stdin").filter(|stdin| !stdin.is_none()) else {
        return Line::Eof;
    };
    let line = intern::intern_static(&mut vm.rt, "readline")
        .and_then(|key| attribute::getattr(&mut vm.rt, stdin, key))
        .and_then(|readline| call::call_value(vm, readline, &[], Value::NONE));
    match line {
        Ok(line) => {
            let text = text_value(line);
            if text.is_empty() {
                return Line::Eof;
            }
            line_of(&text)
        }
        Err(_) if vm.rt.catch(Exc::KeyboardInterrupt) => Line::Interrupt,
        Err(_) => {
            let exception = vm.rt.take_exception();
            let _ = print_exception(vm, exception);
            Line::Eof
        }
    }
}

/// A line read with its terminator: [`Line::Text`] without it, [`Line::Partial`] when
/// there is none (the end of the input).
fn line_of(text: &str) -> Line {
    match text.strip_suffix('\n') {
        Some(text) => Line::Text(text.strip_suffix('\r').unwrap_or(text).to_owned()),
        None => Line::Partial(text.to_owned()),
    }
}

/// How `__main__` was given, which decides its file attributes and loader.
#[derive(Clone, Copy)]
enum MainSource<'a> {
    /// A script file at this absolute path.
    File(&'a str),
    /// A compiled (`.pyc`) script file at this absolute path.
    Compiled(&'a str),
    /// A `TypeScript`/`JavaScript` script file at this absolute path (a command-line
    /// script's real path, which `__file__` then is too).
    TypeScript(&'a str),
    /// The program text of `-c`.
    Command(&'a str),
    /// The program read from stdin.
    Stdin,
    /// `-m`: `runpy` fills the namespace.
    Module,
    /// Interactive mode without a program.
    Interactive,
}

/// [`run`] for a script, up to the exit hooks.
fn run_script(vm: &mut VmThread, path: &str, inspect: bool) -> u8 {
    let configured = vm.state(&MAIN_PATH);
    let path = &Gc::<Str>::exact(configured).map_or_else(|| main_path(path), |text| text.to_string());
    // `python DIR` and `python app.zip` (CPython's `pymain_get_importer`): a path a path
    // importer accepts goes first on `sys.path` and its `__main__` module runs as `-m` would.
    match import::has_path_importer(vm, path) {
        Ok(true) => {
            if let Err(status) = finish_deferred_site(vm) {
                return status;
            }
            return run_importer_main(vm, path, inspect);
        }
        Ok(false) => {}
        Err(_) => return fail(vm, inspect),
    }
    let original = script_os_path();
    let file = original.as_deref().unwrap_or_else(|| Path::new(path));
    let ts = is_ts_or_js_file(Path::new(path));
    let read = if ts {
        source::TsInput::read(file)
    } else {
        fs::read(file).map(source::TsInput::unstamped)
    };
    let input = match read {
        Ok(input) => input,
        Err(error) => {
            let errno = error.raw_os_error().unwrap_or(0);
            let reason = error.to_string();
            let reason = reason.split(" (os error").next().unwrap_or(&reason);
            eprintln!("x2: can't open file '{path}': [Errno {errno}] {reason}");
            return 2;
        }
    };
    if is_pyc_file(path, &input.bytes) {
        if let Err(status) = finish_deferred_site(vm) {
            return status;
        }
        return finish(vm, inspect, |vm| run_compiled_main(vm, path, input.bytes));
    }
    if ts {
        // Bun runs its entry point under its real path (`/var/…` is `/private/var/…` on
        // macOS): the code's file name, so stack frames, `import.meta`, `__filename`, the
        // module registry and `process.argv[1]` (`sys.argv[0]`) agree.
        let real = crate::js_runtime::real_path(path);
        let path = real.as_deref().unwrap_or(path);
        return finish(vm, inspect, |vm| {
            set_script_argv(vm, path)?;
            run_ts_main(vm, path, input)
        });
    }
    let raw = input.bytes;
    let raw = if flags(vm).skip_first_line {
        // CPython pushes the first newline back, so line numbers stay the same.
        raw.iter()
            .position(|byte| *byte == b'\n')
            .map_or_else(Vec::new, |newline| raw[newline..].to_vec())
    } else {
        raw
    };
    let options = source::compile_options(vm);
    let Ok(unit) = source::compile_file(vm, &raw, path, &options) else {
        return fail(vm, inspect);
    };
    finish(vm, inspect, |vm| {
        run_main(vm, unit, MainSource::File(path), None)
    })
}

/// Makes `sys.argv[0]` the path the JS main `path` runs under, which `process.argv[1]`
/// follows (Bun gives the entry point's real path there).
fn set_script_argv(vm: &mut VmThread, path: &str) -> PyResult<()> {
    let sys = vm.sys_module();
    if let Some(argv) = sys_attribute(vm, sys, "argv") {
        let value = string::from_str(&mut vm.rt, path)?;
        let first = Value::int(0).expect("zero");
        objects::container::setitem(&mut vm.rt, argv, first, value)?;
    }
    Ok(())
}

/// CPython's `maybe_pyc_file`: a `.pyc` name, or a file that starts with the first two bytes
/// of the magic number.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "CPython's check is case-sensitive"
)]
fn is_pyc_file(path: &str, raw: &[u8]) -> bool {
    let magic = source::pyc_magic_number_token().to_le_bytes();
    path.ends_with(".pyc") || raw.get(..2) == Some(&magic[..2])
}

/// Whether `path` names a `TypeScript` or `JavaScript` file (`.ts`, `.mts`, `.cts`, `.tsx`,
/// `.js`, `.mjs`, `.cjs`, `.jsx`, in any ASCII case), which runs through the `TypeScript`
/// compiler.
pub(crate) fn is_ts_or_js_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["ts", "mts", "cts", "tsx", "js", "mjs", "cjs", "jsx"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// Runs a `TypeScript`/`JavaScript` main: `__main__` gets the script's file attributes and
/// the JS globals as its builtins; a rejected program raises `SyntaxError`. A
/// `node:worker_threads` worker runs its file through here too (`js_runtime::worker`).
pub(crate) fn run_ts_main(vm: &mut VmThread, path: &str, input: source::TsInput) -> PyResult<()> {
    run_ts_main_code(vm, path, |vm| {
        import::compile_ts_main(vm, Path::new(path), path, input)
    })
}

/// Loads and runs a `TypeScript`/`JavaScript` main program.
fn run_ts_main_code(
    vm: &mut VmThread,
    path: &str,
    load: impl FnOnce(&mut VmThread) -> PyResult<Gc<crate::code::Code>>,
) -> PyResult<()> {
    if vm.state(&JS_PROCESS_MAIN) == Value::FALSE {
        vm.set_state(&JS_PROCESS_MAIN, Value::TRUE);
    }
    // Module and catalog graphs usually survive startup. Keep Python's smaller floor,
    // and let the collector withdraw this allowance as soon as old objects start dying.
    vm.rt.heap_mut().set_startup_major_floor(128 << 20);
    crate::js_runtime::ensure_installed(vm)?;
    let code = load(vm)?;
    let namespace = new_main(vm, MainSource::TypeScript(path))?;
    crate::js_runtime::run_main(vm, namespace, code)
}

/// Runs a `.pyc` main without invoking its importlib loader.
fn run_compiled_main(vm: &mut VmThread, path: &str, mut raw: Vec<u8>) -> PyResult<()> {
    let namespace = new_main(vm, MainSource::Compiled(path))?;
    let (magic, rest) = raw
        .split_first_chunk::<4>()
        .ok_or_else(|| vm.rt.raise(Exc::EOFError, "EOF read where not expected"))?;
    if *magic != source::pyc_magic_number_token().to_le_bytes() {
        return Err(vm
            .rt
            .raise(Exc::RuntimeError, "Bad magic number in .pyc file"));
    }
    // CPython's run_pyc_file reads but ignores flags and the two source metadata words.
    // They describe import-cache validation, not the optimization level of the code.
    let (_, body) = rest
        .split_first_chunk::<12>()
        .ok_or_else(|| vm.rt.raise(Exc::EOFError, "EOF read where not expected"))?;
    let code = if let Some((bytes, tail)) = source::marshalled_unit(body) {
        let length = bytes.len();
        let start = raw.len() - length - tail.len();
        raw.copy_within(start..start + length, 0);
        raw.truncate(length);
        let blob = compiler::cache::Blob::new(raw).map_err(|_| bad_main_code(vm))?;
        gc::scratch(|| blob.verify()).map_err(|_| bad_main_code(vm))?;
        vm.load_blob(blob)?
    } else if source::marshalled_code_kind(body) == Some(1) {
        // Constructed code objects use marshal's other x2 representation.
        read_main_stand_in(vm, body)?
    } else {
        return Err(bad_main_code(vm));
    };
    exec_main(vm, code, namespace)
}

fn bad_main_code(vm: &mut VmThread) -> objects::Raised {
    vm.rt
        .raise(Exc::RuntimeError, "Bad code object in .pyc file")
}

/// Reuses the full marshal reader for the separate encoding of `types.CodeType` stand-ins.
fn read_main_stand_in(vm: &mut VmThread, body: &[u8]) -> PyResult<Gc<crate::code::Code>> {
    let name = intern::intern_static(&mut vm.rt, "marshal")?;
    let level = Value::int(0).expect("zero");
    let marshal = import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    let key = intern::intern_static(&mut vm.rt, "loads")?;
    let loads = attribute::getattr(&mut vm.rt, marshal, key)?;
    let bytes = objects::bytes::from_bytes(&mut vm.rt, body)?;
    call::call_value(vm, loads, &[bytes], Value::NONE)
        .ok()
        .and_then(Gc::<crate::code::Code>::downcast)
        .ok_or_else(|| bad_main_code(vm))
}

/// [`run_script`] for a directory or zip file: the path replaces the script directory as
/// `sys.path[0]` (or goes first under `-P`, as CPython's `pymain_sys_path_add_path0` does) and
/// `runpy._run_module_as_main("__main__", False)` runs it; `runpy` reports a missing
/// `__main__` (`can't find '__main__' module in '…'`, status 1).
fn run_importer_main(vm: &mut VmThread, path: &str, inspect: bool) -> u8 {
    let placed = (|| {
        let entry = string::from_str(&mut vm.rt, path)?;
        let sys = vm.sys_module();
        let key = intern::intern_static(&mut vm.rt, "path")?;
        let search = attribute::getattr(&mut vm.rt, sys, key)?;
        let first = Value::int(0).expect("zero");
        let directory = script_directory(path, env::current_dir().ok().as_deref());
        let current = objects::container::getitem(&mut vm.rt, search, first);
        let replace = if let Ok(current) = current {
            !flags(vm).safe_path
                && Gc::<Str>::downcast(current).is_some_and(|text| text.to_string() == directory)
        } else {
            vm.rt.clear_exception();
            false
        };
        if replace {
            objects::container::setitem(&mut vm.rt, search, first, entry)
        } else {
            let key = intern::intern_static(&mut vm.rt, "insert")?;
            let insert = attribute::getattr(&mut vm.rt, search, key)?;
            call::call_value(vm, insert, &[first, entry], Value::NONE).map(drop)
        }
    })();
    if placed.is_err() {
        return fail(vm, inspect);
    }
    run_module_as_main(vm, "__main__", false, inspect)
}

/// The longest run of spaces and tabs that starts every line holding more than spaces and
/// tabs (CPython's `search_longest_common_leading_whitespace`).
fn common_indent(code: &str) -> &str {
    let mut common: Option<&str> = None;
    for line in code.split('\n') {
        let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        if indent.len() == line.len() {
            continue;
        }
        let shared = common.map_or(indent, |common| {
            let same = common
                .bytes()
                .zip(indent.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            &common[..same]
        });
        if shared.is_empty() {
            return "";
        }
        common = Some(shared);
    }
    common.unwrap_or("")
}

/// `-c` text without the indentation all its lines share (CPython 3.14's `_PyUnicode_Dedent`:
/// spaces and tabs only; a line of only spaces and tabs becomes empty).
fn dedent_command(code: &str) -> Cow<'_, str> {
    let indent = common_indent(code).len();
    if indent == 0 {
        return Cow::Borrowed(code);
    }
    let mut out = String::with_capacity(code.len());
    let mut lines = code.split('\n').peekable();
    while let Some(line) = lines.next() {
        let last = lines.peek().is_none();
        let blank = line.trim_start_matches([' ', '\t']).is_empty();
        if !blank || last {
            out.push_str(line.get(indent..).unwrap_or(""));
        }
        if !last {
            out.push('\n');
        }
    }
    Cow::Owned(out)
}

/// Compiles a Python command as [`Target::Command`] does, without running it.
///
/// # Errors
/// The same source decoding or compilation exceptions as `-c`.
#[cfg(target_os = "emscripten")]
pub fn compile_command(vm: &mut VmThread, code: &str) -> PyResult<CodeUnit> {
    let options = source::compile_options(vm);
    compile_dedented_command(vm, &dedent_command(code), &options).map(|(unit, _)| unit)
}

fn compile_dedented_command(
    vm: &mut VmThread,
    code: &str,
    options: &compiler::Options,
) -> PyResult<(CodeUnit, String)> {
    let text = source::decode(vm, code.as_bytes(), "<string>", SourceKind::Unicode)?;
    let unit = source::compile_text(vm, &text, "<string>", options)?;
    Ok((unit, text))
}

/// [`run`] for `-c cmd`: the text, dedented, is compiled as `<string>` without a coding cookie.
fn run_command(vm: &mut VmThread, code: &str, inspect: bool) -> u8 {
    let dedented = dedent_command(code);
    let code: &str = &dedented;
    let options = source::compile_options(vm);
    let compiled = compile_dedented_command(vm, code, &options);
    let Ok((unit, text)) = compiled else {
        return fail(vm, inspect);
    };
    finish(vm, inspect, |vm| {
        run_main(vm, unit, MainSource::Command(code), Some((text, options)))
    })
}

/// [`run`] for a program read from stdin, compiled as the file `<stdin>`.
fn run_stdin(vm: &mut VmThread, inspect: bool) -> u8 {
    let mut raw = Vec::new();
    let read = io::stdin().lock().read_to_end(&mut raw);
    if let Err(error) = read {
        eprintln!("x2: can't read <stdin>: {error}");
        return 2;
    }
    let options = source::compile_options(vm);
    let Ok((unit, text)) = source::compile_file_with_text(vm, &raw, "<stdin>", options) else {
        return fail(vm, inspect);
    };
    finish(vm, inspect, |vm| {
        run_main(vm, unit, MainSource::Stdin, Some((text, options)))
    })
}

/// [`run`] for `-m mod`: CPython's `pymain_run_module`.
fn run_module(vm: &mut VmThread, name: &str, inspect: bool) -> u8 {
    let Ok(main) = new_main(vm, MainSource::Module) else {
        return fail(vm, inspect);
    };
    if name == "dis" {
        match dis_main(vm) {
            Ok(Some(entry)) => {
                return finish(vm, inspect, |vm| run_dis_main(vm, main, entry));
            }
            Ok(None) => {}
            Err(_) => return fail(vm, inspect),
        }
    }
    run_with_runpy(vm, name, true, inspect)
}

/// `runpy._run_module_as_main(name, alter_argv)` with a fresh `__main__` (CPython's
/// `pymain_run_module`).
fn run_module_as_main(vm: &mut VmThread, name: &str, alter_argv: bool, inspect: bool) -> u8 {
    if new_main(vm, MainSource::Module).is_err() {
        return fail(vm, inspect);
    }
    run_with_runpy(vm, name, alter_argv, inspect)
}

/// Imports `runpy` and calls `runpy._run_module_as_main(name, alter_argv)`; `__main__` exists.
fn run_with_runpy(vm: &mut VmThread, name: &str, alter_argv: bool, inspect: bool) -> u8 {
    let runner = (|| {
        let runpy = intern::intern_static(&mut vm.rt, "runpy")?;
        let level = Value::int(0).expect("zero");
        import::import_name(vm, runpy, Value::NONE, Value::NONE, Value::NONE, level)
    })();
    let Ok(runpy) = runner else {
        eprintln!("Could not import runpy module");
        return fail(vm, inspect);
    };
    let entry = intern::intern_static(&mut vm.rt, "_run_module_as_main")
        .and_then(|key| attribute::getattr(&mut vm.rt, runpy, key));
    let Ok(entry) = entry else {
        eprintln!("Could not access runpy._run_module_as_main");
        return fail(vm, inspect);
    };
    let Ok(module_name) = string::from_str(&mut vm.rt, name) else {
        return fail(vm, inspect);
    };
    let alter = Value::from_bool(alter_argv);
    finish(vm, inspect, |vm| {
        call::call_value(vm, entry, &[module_name, alter], Value::NONE).map(drop)
    })
}

/// The `dis` module for `-m dis` when it is the pinned stdlib's, whose printers x2 replaced
/// with its listings (ADR 0081); `None` for another `dis` (run through `runpy` as usual).
///
/// `runpy` would execute a fresh copy of `dis.py` as `__main__`, whose `disassemble` raises on
/// x2 bytecode, so `-m dis` runs the imported module's `main()` instead.
fn dis_main(vm: &mut VmThread) -> PyResult<Option<Value>> {
    let name = intern::intern_static(&mut vm.rt, "dis")?;
    let level = Value::int(0).expect("zero");
    let dis = import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    let key = intern::intern_static(&mut vm.rt, "disassemble")?;
    let printer = attribute::getattr(&mut vm.rt, dis, key)?;
    // The pinned `dis` has `_x2`'s native printer; a shadowing `dis` keeps a Python function.
    if vm.rt.is_exact(printer, BuiltinType::Function) {
        return Ok(None);
    }
    Ok(Some(dis))
}

/// `-m dis` with x2 listings ([`dis_main`]): what `runpy` sets up for a module run as
/// `__main__` (`sys.argv[0]`, `__main__.__spec__` and `__file__`, so `argparse` names the
/// program `… -m dis`), then `dis.main()`.
fn run_dis_main(vm: &mut VmThread, main: Gc<Dict>, dis: Value) -> PyResult<()> {
    let key = vm.rt.name(Name::File);
    let file = attribute::getattr(&mut vm.rt, dis, key)?;
    let key = vm.rt.name(Name::Spec);
    let spec = attribute::getattr(&mut vm.rt, dis, key)?;
    for (name, value) in [(Name::File, file), (Name::Spec, spec)] {
        let key = vm.rt.name(name);
        dict::setitem(&mut vm.rt, main, key, value)?;
    }
    let sys = vm.sys_module();
    if let Some(argv) = sys_attribute(vm, sys, "argv") {
        let first = Value::int(0).expect("zero");
        objects::container::setitem(&mut vm.rt, argv, first, file)?;
    }
    let key = intern::intern_static(&mut vm.rt, "main")?;
    let entry = attribute::getattr(&mut vm.rt, dis, key)?;
    call::call_value(vm, entry, &[], Value::NONE).map(drop)
}

/// Runs `body`, flushes Rust's standard streams, and reports an uncaught exception
/// ([`fail`]).
fn finish(
    vm: &mut VmThread,
    inspect: bool,
    body: impl FnOnce(&mut VmThread) -> PyResult<()>,
) -> u8 {
    let outcome = body(vm);
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    match outcome {
        Ok(()) => 0,
        Err(_) => fail(vm, inspect),
    }
}

/// Reports the pending exception: [`uncaught`], or under `-i` through `sys.excepthook`
/// even for `SystemExit` (status 1; the interactive loop follows).
fn fail(vm: &mut VmThread, inspect: bool) -> u8 {
    if !inspect {
        return uncaught(vm);
    }
    let exception = vm.rt.take_exception();
    print_exception(vm, exception).unwrap_or(1)
}

/// Reports the pending exception without ending the program (CPython's `PyErr_Print`
/// outside `-i`): `Some(status)` for `SystemExit`, else it is printed and `None`.
fn print_error(vm: &mut VmThread) -> Option<u8> {
    let exception = vm.rt.take_exception();
    if is_system_exit(&vm.rt, exception) {
        return Some(system_exit(vm, exception));
    }
    print_exception(vm, exception)
}

/// Reports the pending exception as CPython's `PyErr_Print` does for the C API.
///
/// A `SystemExit` ends the process with its status ([`exit_process`]); anything else is
/// printed through `sys.excepthook` and cleared. Nothing is pending afterwards.
pub fn print_pending_error(vm: &mut VmThread) {
    if !vm.rt.is_pending() {
        return;
    }
    if let Some(status) = print_error(vm) {
        exit_process(vm, i32::from(status));
    }
}

/// CPython's `Py_Exit`: the shutdown sequence of [`run`] (exit hooks, finalizing, the
/// finalizers due at exit, the stream flush, the statistics reports), then the process exits
/// with `status`.
pub fn exit_process(vm: &mut VmThread, status: i32) -> ! {
    if vm.rt.is_pending() {
        vm.rt.clear_exception();
    }
    vm.run_exit_hooks();
    vm.set_finalizing();
    if vm.state(&JS_PROCESS_MAIN) != Value::TRUE {
        vm.finalize_at_exit();
    }
    vm.flush_std_streams();
    vm.print_cache_stats();
    vm.print_gc_stats();
    if vm.state(&JS_PROCESS_MAIN) == Value::TRUE {
        exit_js_process(status);
    }
    std::process::exit(status)
}

/// Ends a process-owned JS main after guest hooks, streams and statistics have finished.
pub fn exit_js_process(status: i32) -> ! {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::standalone::cleanup();
    #[cfg(unix)]
    // SAFETY: a null argument flushes all open C stdio streams (including C extension
    // output); guest shutdown is complete and no native exit handlers are required.
    unsafe {
        libc::fflush(std::ptr::null_mut());
        pal::exit_immediately(status as u8)
    }
    #[cfg(not(unix))]
    std::process::exit(status)
}

/// The script path's OS bytes when they are not UTF-8 ([`set_script_os_path`]): the
/// command line holds their lossy text, so the file is opened, and `__file__` made, from
/// these instead.
static SCRIPT_OS_PATH: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();

/// Preserves a non-Unicode script path through opening and decoding `__file__`.
pub fn set_script_os_path(path: std::ffi::OsString) {
    let _ = SCRIPT_OS_PATH.set(path);
}

/// [`SCRIPT_OS_PATH`] made absolute as [`main_path`] makes a text path.
fn script_os_path() -> Option<PathBuf> {
    let path = Path::new(SCRIPT_OS_PATH.get()?);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(env::current_dir().ok()?.join(path))
    }
}

/// The Python `str` of the main script's absolute path `path`: the `surrogateescape`
/// decoding of its OS bytes when they are not UTF-8.
fn main_path_value(vm: &mut VmThread, path: &str) -> PyResult<Value> {
    match script_os_path() {
        Some(original) => decode_os_string(&mut vm.rt, original.as_os_str()),
        None => string::from_str(&mut vm.rt, path),
    }
}

/// The name a script given on the command line runs under.
///
/// CPython 3.9+ (`_Py_abspath` on `sys.argv[0]`'s file): an absolute path stays exactly as
/// given; a relative one is appended to the current directory as `getcwd()` reports it (the
/// physical path, e.g. `/private/tmp/…` for a shell in `/tmp` on macOS) with one `/`, without
/// normalising `.`, `..` or repeated slashes and without resolving symlinks in the script's
/// own path (`./sub/../s.py` in `/private/tmp/p` → `/private/tmp/p/./sub/../s.py`). If the
/// current directory cannot be read the path stays as given. `sys.argv[0]` keeps the path as
/// typed; `sys.path[0]` is the `realpath` of this path's directory.
pub fn main_path(path: &str) -> String {
    if path.starts_with('/') {
        return path.to_owned();
    }
    main_path_in(path, env::current_dir().ok().as_deref())
}

/// [`main_path`] against the current directory `cwd` (`None` when it cannot be read).
fn main_path_in(path: &str, cwd: Option<&Path>) -> String {
    match cwd {
        Some(cwd) if !path.starts_with('/') => format!("{}/{path}", cwd.display()),
        _ => path.to_owned(),
    }
}

/// Creates `__main__` (see the module docs), enters it in `sys.modules` and returns its
/// namespace.
fn new_main(vm: &mut VmThread, main_source: MainSource<'_>) -> PyResult<Gc<Dict>> {
    let name = intern::intern_static(&mut vm.rt, "__main__")?;
    let main = module::new(&mut vm.rt, name)?;
    let namespace = module::namespace(main);
    let script_file = match main_source {
        MainSource::File(path) | MainSource::Compiled(path) => main_path_value(vm, path)?,
        // A JS main runs under the path it was compiled for (its real path, as in Bun).
        MainSource::TypeScript(path) => string::from_str(&mut vm.rt, path)?,
        _ => Value::NONE,
    };
    let loader = match main_source {
        MainSource::File(_) => import::main_source_loader(vm, name, script_file)?,
        MainSource::Compiled(_) => import::main_sourceless_loader(vm, name, script_file)?,
        MainSource::TypeScript(_) => import::main_ts_loader(vm, name, script_file)?,
        MainSource::Command(_)
        | MainSource::Stdin
        | MainSource::Module
        | MainSource::Interactive => import::builtin_importer(vm)?,
    };
    let loader_key = vm.rt.name(Name::Loader);
    dict::setitem(&mut vm.rt, namespace, loader_key, loader)?;
    let modules = Gc::<Dict>::exact(vm.modules());
    let builtins_module = match modules {
        Some(modules) => {
            let key = intern::intern_static(&mut vm.rt, "builtins")?;
            dict::lookup(&mut vm.rt, modules, key)?
        }
        None => None,
    };
    let builtins = match builtins_module {
        Some(module) => module,
        None if vm.builtins().is_dict() => vm.builtins(),
        None => dict::new(&mut vm.rt)?,
    };
    let builtins_key = vm.rt.name(Name::Builtins);
    dict::setitem(&mut vm.rt, namespace, builtins_key, builtins)?;
    let file = match main_source {
        MainSource::File(_) | MainSource::Compiled(_) | MainSource::TypeScript(_) => {
            Some(script_file)
        }
        MainSource::Stdin => Some(intern::intern_static(&mut vm.rt, "<stdin>")?),
        MainSource::Command(_) | MainSource::Module | MainSource::Interactive => None,
    };
    if let Some(file) = file {
        let file_key = vm.rt.name(Name::File);
        dict::setitem(&mut vm.rt, namespace, file_key, file)?;
    }
    if let Some(modules) = modules {
        let main_value = main.value(&vm.rt);
        dict::setitem(&mut vm.rt, modules, name, main_value)?;
    }
    Ok(namespace)
}

/// Creates `__main__` and runs `unit` in it, retaining source when there is no file.
fn run_main(
    vm: &mut VmThread,
    unit: CodeUnit,
    main_source: MainSource<'_>,
    retained: Option<(String, compiler::Options)>,
) -> PyResult<()> {
    let code = crate::code::load_owned(vm, unit)?;
    if let Some((text, options)) = retained {
        crate::code::retain(
            code,
            crate::code::Retained::Text {
                text: text.into_boxed_str(),
                mode: frontend::ast::Mode::Module,
                options,
            },
        );
    }
    let namespace = new_main(vm, main_source)?;
    if let MainSource::Command(text) = main_source {
        let code_value = code.value(&vm.rt);
        register_source(vm, code_value, text, "<string>")?;
    }
    exec_main(vm, code, namespace)
}

/// Runs `code` with `__main__`'s `namespace` as globals and locals.
fn exec_main(vm: &mut VmThread, code: Gc<crate::code::Code>, namespace: Gc<Dict>) -> PyResult<()> {
    let code_value = code.value(&vm.rt);
    let globals = namespace.value(&vm.rt);
    let builtins = if vm.builtins().is_dict() {
        vm.builtins()
    } else {
        dict::new(&mut vm.rt)?
    };
    let function = function::new(vm, code, globals, builtins)?;
    // CPython's `run_eval_code_obj` raises the `exec` audit event for the main code.
    vm.audit("exec", &[code_value])?;
    call::run_with_locals(vm, function, globals).map(drop)
}

/// CPython's `run_mod` for `-c` and interactive statements:
/// `linecache._register_code(code, text, filename)`, so tracebacks and `linecache` show the
/// lines.
fn register_source(
    vm: &mut VmThread,
    code: Value,
    text: &str,
    filename: &'static str,
) -> PyResult<()> {
    let name = intern::intern_static(&mut vm.rt, "linecache")?;
    let level = Value::int(0).expect("zero");
    let linecache = import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    let key = intern::intern_static(&mut vm.rt, "_register_code")?;
    let register = attribute::getattr(&mut vm.rt, linecache, key)?;
    let source = string::from_str(&mut vm.rt, text)?;
    let filename = intern::intern_static(&mut vm.rt, filename)?;
    call::call_value(vm, register, &[code, source, filename], Value::NONE).map(drop)
}

/// Reports the pending uncaught exception and returns the exit status (CPython's
/// `_PyErr_PrintEx`, probed on 3.14.6).
///
/// `SystemExit` exits without touching `sys`. Before the hook runs, the audit event
/// `sys.excepthook` is raised with `(hook or None, type, value, traceback)`; an audit hook
/// raising `RuntimeError` silences the report, any other error is reported as unraisable
/// (`Exception ignored in audit hook`) and the report continues.
///
/// Anything else first becomes `sys.last_exc`
/// (with `last_type`, `last_value`, `last_traceback`), then goes to `sys.excepthook(type,
/// value, traceback)`: missing → `sys.excepthook is missing` and the traceback; the default
/// `sys.__excepthook__` → the traceback directly; a hook that raises `SystemExit` → that exit
/// status; a hook that raises anything else (including a non-callable hook's `TypeError`) →
/// `Error in sys.excepthook:`, its error, a blank line, `Original exception was:` and the
/// original. Without a `sys` module the traceback is printed directly.
fn uncaught(vm: &mut VmThread) -> u8 {
    let exception = vm.rt.take_exception();
    if is_system_exit(&vm.rt, exception) {
        return system_exit(vm, exception);
    }
    if vm.state(&JS_PROCESS_MAIN) == Value::TRUE
        && let Some(text) = crate::js_runtime::format_stack_overflow(&mut vm.rt, exception)
    {
        traceback::write_to_sys_stderr(vm, &text);
        return 1;
    }
    print_exception(vm, exception).unwrap_or(1)
}

/// [`uncaught`]'s report of a non-`SystemExit` exception (`sys.last_exc`, the audit event,
/// `sys.excepthook`); `Some(status)` only when the hook itself raised `SystemExit`.
fn print_exception(vm: &mut VmThread, exception: Value) -> Option<u8> {
    if mro::is_subtype(
        vm.rt.type_of(exception),
        vm.rt.ty(BuiltinType::KeyboardInterrupt),
    ) {
        UNHANDLED_KEYBOARD_INTERRUPT.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    let sys = vm.sys_module();
    if sys.is_none() {
        eprint!("{}", traceback::format_exception(vm, exception));
        return None;
    }
    let exception_type = vm.rt.type_of(exception).value(&vm.rt);
    let exception_traceback = traceback::exception_field(&mut vm.rt, exception, Name::Traceback)
        .unwrap_or_else(|_| {
            vm.rt.clear_exception();
            Value::NONE
        });
    for (name, value) in [
        ("last_exc", exception),
        ("last_type", exception_type),
        ("last_value", exception),
        ("last_traceback", exception_traceback),
    ] {
        set_sys_attribute(vm, sys, name, value);
    }
    let hook = sys_attribute(vm, sys, "excepthook");
    let audit_args = [
        hook.unwrap_or(Value::NONE),
        exception_type,
        exception,
        exception_traceback,
    ];
    if vm.audit("sys.excepthook", &audit_args).is_err() {
        if vm.rt.catch(Exc::RuntimeError) {
            return None;
        }
        traceback::write_unraisable_message(vm, Value::NONE, "Exception ignored in audit hook");
    }
    // Every report goes to `sys.stderr` (fd 2 only without one), as CPython's
    // `PySys_WriteStderr` and default hook write: a program may have replaced the stream.
    let Some(hook) = hook else {
        let text = format!(
            "sys.excepthook is missing\n{}",
            traceback::format_exception(vm, exception)
        );
        traceback::write_to_sys_stderr(vm, &text);
        return None;
    };
    if Some(hook) == sys_attribute(vm, sys, "__excepthook__") {
        crate::exc::print_exception(vm, exception);
        return None;
    }
    let args = [exception_type, exception, exception_traceback];
    if call::call_value(vm, hook, &args, Value::NONE).is_ok() {
        return None;
    }
    let failure = vm.rt.take_exception();
    if is_system_exit(&vm.rt, failure) {
        return Some(system_exit(vm, failure));
    }
    let failure_text = traceback::format_exception(vm, failure);
    let original_text = traceback::format_exception(vm, exception);
    let text = format!(
        "Error in sys.excepthook:\n{failure_text}\nOriginal exception was:\n{original_text}"
    );
    traceback::write_to_sys_stderr(vm, &text);
    None
}

/// The exit status a `SystemExit` `exception` carries, as the process would exit with it (a
/// non-integer code counts as 1, without printing it); `None` for any other exception. For a
/// `node:worker_threads` worker, whose exit code goes to its parent.
pub(crate) fn system_exit_status(vm: &mut VmThread, exception: Value) -> Option<u8> {
    if !is_system_exit(&vm.rt, exception) {
        return None;
    }
    Some(exit_code(vm, exception).0.unwrap_or(1))
}

/// True when `exception` is a `SystemExit`.
fn is_system_exit(rt: &Rt, exception: Value) -> bool {
    mro::is_subtype(rt.type_of(exception), rt.ty(BuiltinType::SystemExit))
}

/// `getattr(sys, name)`, `None` when missing (lookup errors are dropped).
fn sys_attribute(vm: &mut VmThread, sys: Value, name: &'static str) -> Option<Value> {
    let rt = &mut vm.rt;
    let found = intern::intern_static(rt, name)
        .and_then(|key| attribute::getattr_opt(rt, sys, key))
        .ok()
        .flatten();
    rt.clear_exception();
    found
}

/// `setattr(sys, name, value)`, errors dropped.
fn set_sys_attribute(vm: &mut VmThread, sys: Value, name: &'static str, value: Value) {
    let rt = &mut vm.rt;
    let stored =
        intern::intern_static(rt, name).and_then(|key| attribute::setattr(rt, sys, key, value));
    if stored.is_err() {
        rt.clear_exception();
    }
}

/// The exit status for an uncaught `SystemExit` (CPython's `_Py_HandleSystemExit`).
fn system_exit(vm: &mut VmThread, exception: Value) -> u8 {
    let code = exit_code(vm, exception);
    if let Some(status) = code.0 {
        return status;
    }
    let message = code.1;
    // `PyFile_WriteObject(code, sys.stderr, Py_PRINT_RAW)` and a newline, so the stream's
    // error handler (`backslashreplace`) applies to lone surrogates.
    let written = (|| -> PyResult<bool> {
        let sys = vm.sys_module();
        if sys.is_none() {
            return Ok(false);
        }
        let key = intern::intern_static(&mut vm.rt, "stderr")?;
        let Some(stream) =
            attribute::getattr_opt(&mut vm.rt, sys, key)?.filter(|stream| !stream.is_none())
        else {
            return Ok(false);
        };
        let key = intern::intern_static(&mut vm.rt, "write")?;
        let write = attribute::getattr(&mut vm.rt, stream, key)?;
        call::call_value(vm, write, &[message], Value::NONE)?;
        let newline = string::from_str(&mut vm.rt, "\n")?;
        call::call_value(vm, write, &[newline], Value::NONE)?;
        Ok(true)
    })();
    if !matches!(written, Ok(true)) {
        vm.rt.clear_exception();
        let text = Gc::<Str>::downcast(message).map_or_else(String::new, |text| text.to_string());
        eprintln!("{text}");
    }
    1
}

/// A `SystemExit`'s status, or (`None`, its code as `str`) when the code is printed and
/// the status is 1 (CPython's `_Py_HandleSystemExit`).
fn exit_code(vm: &mut VmThread, exception: Value) -> (Option<u8>, Value) {
    let rt = &mut vm.rt;
    let code = intern::intern_static(rt, "code")
        .and_then(|key| attribute::getattr_opt(rt, exception, key))
        .ok()
        .flatten()
        .unwrap_or(Value::NONE);
    rt.clear_exception();
    if code.is_none() {
        return (Some(0), Value::NONE);
    }
    // An instance of an int subclass (`enum.IntEnum`: pytest's `ExitCode.OK`) is an int code too,
    // as CPython's `PyLong_Check` accepts it; its value is what `int.__index__` gives.
    let code =
        if !code.is_int_or_bool() && mro::is_subtype(rt.type_of(code), rt.ty(BuiltinType::Int)) {
            if let Ok(value) = number::index(rt, code) {
                value
            } else {
                rt.clear_exception();
                code
            }
        } else {
            code
        };
    if code.is_int_or_bool() {
        return (Some(code.as_int() as u8), Value::NONE);
    }
    if code.is_bigint() {
        return (Some(u8::MAX), Value::NONE);
    }
    if let Ok(text) = repr::to_str(rt, code) {
        (None, text)
    } else {
        rt.clear_exception();
        (Some(1), Value::NONE)
    }
}

#[cfg(test)]
mod tests {
    use super::{CliError, Command, Install, dedent_command, parse_command_line};

    #[test]
    fn an_installation_is_found_by_its_landmark_above_a_base() {
        let root = std::env::temp_dir().join(format!("x2-install-{}", std::process::id()));
        let prefix = root.join("prefix");
        let landmark = prefix.join(Install::LANDMARK);
        std::fs::create_dir_all(landmark.parent().expect("a directory")).expect("mkdir");
        std::fs::create_dir_all(root.join("venv/bin")).expect("mkdir");
        std::fs::write(&landmark, "0123abcd\n").expect("write landmark");
        let found = Install::find(&[root.join("venv/bin"), prefix.join("bin")]);
        let unrelated = Install::find(&[root.join("venv/bin")]);
        std::fs::remove_dir_all(&root).expect("clean up");
        assert_eq!(
            found,
            Some(Install {
                prefix: prefix.clone(),
                bootstrap_digest: "0123abcd".to_owned(),
            })
        );
        let found = found.expect("found");
        assert_eq!(found.stdlib(), prefix.join("lib/python3.15"));
        assert_eq!(found.include(), prefix.join("include/python3.15"));
        assert_eq!(unrelated, None);
    }

    #[test]
    fn gc_at_requires_a_positive_ordinal_and_conflicts_with_stress() {
        let parse = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            parse_command_line(&args, &|_| None)
        };
        let Command::Run(invocation) =
            parse(&["--gc-at=42", "--gc-verify"]).expect("valid options")
        else {
            panic!("expected an invocation");
        };
        assert_eq!(
            invocation.config.gc_at.map(core::num::NonZeroU64::get),
            Some(42)
        );
        for args in [
            &["--gc-at=0"][..],
            &["--gc-at=-1"][..],
            &["--gc-at=18446744073709551616"][..],
            &["--gc-stress", "--gc-at=1"][..],
            &["--gc-at=1", "--gc-stress"][..],
        ] {
            assert!(matches!(parse(args), Err(CliError::Usage(_))), "{args:?}");
        }
    }

    #[test]
    fn command_text_loses_the_indentation_all_its_lines_share() {
        assert_eq!(dedent_command("print(1)\n  x"), "print(1)\n  x");
        assert_eq!(
            dedent_command("\n    a\n      b\n  \n    c\n    "),
            "\na\n  b\n\nc\n"
        );
        assert_eq!(dedent_command("\t\ta\n\t\tb"), "a\nb");
        assert_eq!(dedent_command("  a\n\tb"), "  a\n\tb");
        assert_eq!(dedent_command("    a\n  "), "a\n");
    }
}
