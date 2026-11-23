const encoder = new TextEncoder();
const decoder = new TextDecoder();
const asyncCall = { async: true };
// wasm32 CompileText: pointer, length, capacity.
const compileTextSize = 3 * 4;

function languageCode(language) {
  switch (language) {
    case 'py': return 0;
    case 'js': return 1;
    default: throw new TypeError('x2 language must be "py" or "js"');
  }
}

/** Loads a browser x2 build. stdout and stderr receive output lines. */
export async function createInterpreter(
  moduleUrl = new URL('./x2-browser.js', import.meta.url),
  { stdout = console.log, stderr = console.error } = {},
) {
  const { default: instantiate } = await import(moduleUrl);
  let diagnostics = null;
  const module = await instantiate({
    print: stdout,
    printErr(line) {
      if (diagnostics === null) stderr(line);
      else diagnostics.push(line);
    },
  });
  let running = false;
  let failed = false;

  function flushOutput() {
    // Rust and Python flush their own buffers, but Emscripten's TTY still holds
    // any unterminated line. Deliver it before the next call can change sinks.
    for (let fd = 1; fd <= 2; fd++) {
      const stream = module.FS.getStream(fd);
      if (stream?.tty) stream.stream_ops.fsync(stream);
    }
  }

  async function withSource(source, call, resultSize = 0) {
    if (running) throw new Error('This x2 instance is already running');
    if (failed) throw new Error('This x2 instance trapped; create a new one');
    running = true;
    try {
      const bytes = encoder.encode(source);
      const ptr = module._malloc(Math.max(1, bytes.length + resultSize));
      if (!ptr) throw new Error('Could not allocate source buffer');
      try {
        // The aligned result, if any, sits before the source in the same allocation.
        const sourcePtr = ptr + resultSize;
        module.HEAPU8.set(bytes, sourcePtr);
        return await call(sourcePtr, bytes.length, ptr);
      } catch (error) {
        // A JS exception can interrupt Asyncify before the VM has resumed its stack.
        failed = true;
        throw error;
      } finally {
        if (!failed) module._free(ptr);
      }
    } finally {
      running = false;
    }
  }

  return {
    /** Runs Python (`py`) or JavaScript (`js`) in a fresh interpreter. */
    async run(source, { language = 'py', gcStress = false } = {}) {
      const tag = languageCode(language);
      return withSource(source, async (ptr, len) => {
        const status = await module.ccall(
          'x2_browser_run', 'number', ['number', 'number', 'number', 'number'],
          [ptr, len, Number(gcStress), tag], asyncCall,
        );
        flushOutput();
        return status;
      });
    },

    /** Returns canonical bytecode and compile diagnostics without executing source. */
    async compile(source, { language = 'py' } = {}) {
      const tag = languageCode(language);
      return withSource(source, async (ptr, len, output) => {
        diagnostics = [];
        try {
          const status = await module.ccall(
            'x2_browser_compile', 'number', ['number', 'number', 'number', 'number'],
            [ptr, len, tag, output], asyncCall,
          );
          try {
            flushOutput();
            // The call can grow Wasm memory; read from the current heap, not a cached view.
            const heap = module.HEAPU8;
            const result = new DataView(heap.buffer, output, compileTextSize);
            const start = result.getUint32(0, true);
            const end = start + result.getUint32(4, true);
            const text = decoder.decode(heap.subarray(start, end));
            if (diagnostics.length > 0) diagnostics.push('');
            const warnings = diagnostics.join('\n');
            return {
              bytecode: status === 0 ? text : '',
              diagnostics: status === 0 ? warnings : warnings + text,
              status,
            };
          } finally {
            module._x2_browser_free_compile_text(output);
          }
        } finally {
          diagnostics = null;
        }
      }, compileTextSize);
    },
  };
}
