// bun:sqlite — synchronous SQLite connections using x2's _sqlite3. SQLite's own
// compiler, not a JS SQL scanner, supplies statement boundaries and bind indexes.
import * as py from "py:builtins";
import { callKw } from "internal:py";
import { lazyModule } from "internal:pyutil";
import { pathToFileURL } from "node:url";
import { Buffer } from "node:buffer";

// The Python connection, statement and cursor have interpreter-owned lifetimes.
type Native = any;
// `_sqlite3` (and with it `functools` and Python's `site`) loads with the first database.
const sqlite: () => Native = lazyModule("_sqlite3");
const statements: () => Native = lazyModule("_x2_sqlite3");
type OpenOptions = { readonly?: boolean; readwrite?: boolean; create?: boolean; strict?: boolean; safeIntegers?: boolean };
type Prepared = [Native, string, (string | null)[], boolean];

export const constants = {
    SQLITE_OPEN_READONLY: 1, SQLITE_OPEN_READWRITE: 2, SQLITE_OPEN_CREATE: 4,
    SQLITE_OPEN_DELETEONCLOSE: 8, SQLITE_OPEN_EXCLUSIVE: 16, SQLITE_OPEN_AUTOPROXY: 32,
    SQLITE_OPEN_URI: 64, SQLITE_OPEN_MEMORY: 128, SQLITE_OPEN_MAIN_DB: 256,
    SQLITE_OPEN_TEMP_DB: 512, SQLITE_OPEN_TRANSIENT_DB: 1024, SQLITE_OPEN_MAIN_JOURNAL: 2048,
    SQLITE_OPEN_TEMP_JOURNAL: 4096, SQLITE_OPEN_SUBJOURNAL: 8192, SQLITE_OPEN_SUPER_JOURNAL: 16384,
    SQLITE_OPEN_NOMUTEX: 32768, SQLITE_OPEN_FULLMUTEX: 65536, SQLITE_OPEN_SHAREDCACHE: 131072,
    SQLITE_OPEN_PRIVATECACHE: 262144, SQLITE_OPEN_WAL: 524288, SQLITE_OPEN_NOFOLLOW: 16777216,
    SQLITE_OPEN_EXRESCODE: 33554432, SQLITE_PREPARE_PERSISTENT: 1, SQLITE_PREPARE_NORMALIZE: 2,
    SQLITE_PREPARE_NO_VTAB: 4, SQLITE_DESERIALIZE_READONLY: 4,
    SQLITE_FCNTL_LOCKSTATE: 1, SQLITE_FCNTL_GET_LOCKPROXYFILE: 2, SQLITE_FCNTL_SET_LOCKPROXYFILE: 3,
    SQLITE_FCNTL_LAST_ERRNO: 4, SQLITE_FCNTL_SIZE_HINT: 5, SQLITE_FCNTL_CHUNK_SIZE: 6,
    SQLITE_FCNTL_FILE_POINTER: 7, SQLITE_FCNTL_SYNC_OMITTED: 8, SQLITE_FCNTL_WIN32_AV_RETRY: 9,
    SQLITE_FCNTL_PERSIST_WAL: 10, SQLITE_FCNTL_OVERWRITE: 11, SQLITE_FCNTL_VFSNAME: 12,
    SQLITE_FCNTL_POWERSAFE_OVERWRITE: 13, SQLITE_FCNTL_PRAGMA: 14, SQLITE_FCNTL_BUSYHANDLER: 15,
    SQLITE_FCNTL_TEMPFILENAME: 16, SQLITE_FCNTL_MMAP_SIZE: 18, SQLITE_FCNTL_TRACE: 19,
    SQLITE_FCNTL_HAS_MOVED: 20, SQLITE_FCNTL_SYNC: 21, SQLITE_FCNTL_COMMIT_PHASETWO: 22,
    SQLITE_FCNTL_WIN32_SET_HANDLE: 23, SQLITE_FCNTL_WAL_BLOCK: 24, SQLITE_FCNTL_ZIPVFS: 25,
    SQLITE_FCNTL_RBU: 26, SQLITE_FCNTL_VFS_POINTER: 27, SQLITE_FCNTL_JOURNAL_POINTER: 28,
    SQLITE_FCNTL_WIN32_GET_HANDLE: 29, SQLITE_FCNTL_PDB: 30, SQLITE_FCNTL_BEGIN_ATOMIC_WRITE: 31,
    SQLITE_FCNTL_COMMIT_ATOMIC_WRITE: 32, SQLITE_FCNTL_ROLLBACK_ATOMIC_WRITE: 33,
    SQLITE_FCNTL_LOCK_TIMEOUT: 34, SQLITE_FCNTL_DATA_VERSION: 35, SQLITE_FCNTL_SIZE_LIMIT: 36,
    SQLITE_FCNTL_CKPT_DONE: 37, SQLITE_FCNTL_RESERVE_BYTES: 38, SQLITE_FCNTL_CKPT_START: 39,
    SQLITE_FCNTL_EXTERNAL_READER: 40, SQLITE_FCNTL_CKSM_FILE: 41, SQLITE_FCNTL_RESET_CACHE: 42,
};

export class SQLiteError extends Error {
    code: string;
    errno: number;
    constructor(cause: Native) {
        if (!(cause instanceof sqlite().Error)) throw new TypeError("SQLiteError can only be constructed by bun:sqlite");
        super(py.str(cause));
        this.name = "SQLiteError";
        this.code = cause.sqlite_errorname;
        this.errno = cause.sqlite_errorcode;
    }
}

function failed(e: Native): never {
    if (e instanceof sqlite().Error) throw new SQLiteError(e);
    throw e;
}

function blob(value: Native): boolean {
    return ArrayBuffer.isView(value) || value instanceof ArrayBuffer;
}

function parameter(value: Native): Native {
    if (value == null) return null;
    switch (typeof value) {
        case "number": case "boolean": case "string": return value;
        case "bigint": return py.int(String(BigInt.asIntN(64, value)));
    }
    if (blob(value)) return py.bytes(value instanceof ArrayBuffer ? new Uint8Array(value) : value);
    throw new TypeError("Binding expected string, TypedArray, boolean, number, bigint or null");
}

function bind(names: (string | null)[], args: Native[], strict: boolean): Native[] {
    const first = args[0];
    if (first !== null && typeof first === "object" && !Array.isArray(first) && !blob(first)) {
        return names.map((key, i) => {
            const short = key && key[0] !== "?" ? key.slice(1) : key;
            if (key !== null) {
                if (strict && short in first) return parameter(first[short]);
                if (key in first) return parameter(first[key]);
                if (!strict && short in first) return parameter(first[short]);
            }
            if (strict) throw new Error(`Missing parameter "${short ?? `?${i + 1}`}"`);
            return null;
        });
    }
    const values = Array.isArray(first) ? first : args;
    if (values.length !== names.length) throw new Error(`SQLite query expected ${names.length} values, received ${values.length}`);
    if (values !== args) return values.map(parameter); // Do not retain or modify the caller's array.
    for (let i = 0; i < args.length; i++) args[i] = parameter(args[i]);
    return args;
}

type Connection = { db: Native; strict: boolean; safe: boolean };

export class Statement<Row = Record<string, unknown>, Params extends Native[] = Native[]> {
    #connection: Connection;
    #stmt: Native;
    #names: (string | null)[];
    #bound: Native[];
    #cursor: Native = null;
    #finalized = false;
    #readonly: boolean;
    #safe: boolean;

    constructor(connection: Connection, compiled: Prepared, args: Native[]) {
        this.#connection = connection;
        this.#stmt = compiled[0];
        this.#names = compiled[2];
        this.#readonly = compiled[3];
        this.#safe = connection.safe;
        this.#bound = args.length ? bind(this.#names, args, connection.strict) : Array(this.#names.length).fill(null);
    }

    get isFinalized(): boolean { return this.#finalized; }
    get paramsCount(): number { return this.#names.length; }
    get columnNames(): string[] { return py.list(statements().columns(this.#stmt)); }
    get readonly(): boolean { return this.#readonly; }
    get reader(): boolean { return py.len(statements().columns(this.#stmt)) !== 0; }
    safeIntegers(value?: boolean): this | boolean {
        if (value === undefined) return this.#safe;
        this.#safe = value;
        return this;
    }

    #bind(args: Native[]): void {
        if (this.#finalized) throw new Error("Statement has finalized");
        if (!this.#connection.db) throw new RangeError("Cannot use a closed database");
        if (args.length && this.#names.length) this.#bound = bind(this.#names, args, this.#connection.strict);
    }

    #query(args: Native[], mode: number): Native {
        this.#bind(args);
        try {
            this.#cursor ??= this.#connection.db.cursor();
            return statements().query(this.#cursor, this.#stmt, this.#bound, mode, this.#safe);
        } catch (e) { failed(e); }
    }
    get(...args: Params): Row | null { return this.#query(args, 0); }
    all(...args: Params): Row[] { return this.#query(args, 1); }
    values(...args: Params): Native[][] { return this.#query(args, 2); }
    *iterate(...args: Params): IterableIterator<Row> {
        this.#bind(args);
        // An iterator owns its cursor across yields. If abandoned, its cursor can be
        // collected and release the read lock even while the Statement remains live.
        const cursor = this.#connection.db.cursor();
        try {
            const native = statements();
            native.execute(cursor, this.#stmt, this.#bound);
            for (;;) { const row = native.next_row(cursor, this.#safe); if (row === null) return; yield row; }
        } catch (e) { failed(e); } finally { cursor.close(); }
    }
    run(...args: Params): { changes: number; lastInsertRowid: bigint | number } {
        const db = this.#connection.db;
        if (!db) throw new RangeError("Cannot use a closed database");
        const before: number = db.total_changes;
        const lastInsertRowid = this.#query(args, 3);
        return { changes: db.total_changes - before, lastInsertRowid };
    }
    finalize(): void {
        if (!this.#finalized) {
            if (this.#connection.db) statements().finalize(this.#stmt);
            this.#finalized = true;
            this.#cursor = null;
            this.#bound = [];
        }
    }
    [Symbol.dispose](): void { this.finalize(); }
}

export class Database {
    static MAX_QUERY_CACHE_SIZE = 20;
    readonly filename: string;
    #connection: Connection;
    #cache = new Map<string, Statement>();
    #savepoint = 0;

    constructor(filename = ":memory:", options: OpenOptions | number = {}) {
        if (typeof filename !== "string") throw new TypeError("Expected a filename");
        let readonly: boolean, create: boolean;
        if (typeof options === "number") {
            readonly = !!(options & constants.SQLITE_OPEN_READONLY);
            create = !!(options & constants.SQLITE_OPEN_CREATE);
            options = {};
        } else {
            readonly = options.readonly === true || options.readwrite === false;
            if (readonly && (options.create || options.readwrite)) throw new Error('A read-only database ("readonly: true" or "readwrite: false") cannot have "create: true" or "readwrite: true"');
            create = options.create ?? (!readonly && options.readwrite === undefined);
        }
        this.filename = filename;
        const memory = filename === ":memory:" || filename === "";
        if (memory && readonly) throw new Error("Cannot open an anonymous database in read-only mode.");
        const uri = !memory && (readonly || !create);
        const target = uri ? `${pathToFileURL(filename).href}?mode=${readonly ? "ro" : "rw"}` : filename;
        try {
            const db = callKw(sqlite().connect, [target], { timeout: 0, isolation_level: null, uri });
            this.#connection = { db, strict: !!options.strict, safe: !!options.safeIntegers };
        } catch (e) { failed(e); }
    }

    static open(filename?: string, options?: OpenOptions | number): Database { return new Database(filename, options); }
    #db(): Native {
        if (!this.#connection.db) throw new RangeError("Cannot use a closed database");
        return this.#connection.db;
    }
    get inTransaction(): boolean { return this.#db().in_transaction; }
    #compile(sql: string): Prepared | null {
        if (typeof sql !== "string") throw new TypeError("Expected a SQL string");
        try { return statements().prepare(this.#db(), sql); } catch (e) { failed(e); }
    }
    prepare<Row = Record<string, unknown>, Params extends Native[] = Native[]>(sql: string, ...bindings: Native[]): Statement<Row, Params> {
        const compiled = this.#compile(sql);
        if (!compiled) throw new RangeError("Invalid SQL statement");
        return new Statement(this.#connection, compiled, bindings);
    }
    query<Row = Record<string, unknown>, Params extends Native[] = Native[]>(sql: string): Statement<Row, Params> {
        const cached = this.#cache.get(sql);
        if (cached && !cached.isFinalized) return cached as Statement<Row, Params>;
        const stmt = this.prepare<Row, Params>(sql);
        if (cached || this.#cache.size < Database.MAX_QUERY_CACHE_SIZE) this.#cache.set(sql, stmt as Statement);
        return stmt;
    }
    clearQueryCache(): void {
        for (const stmt of this.#cache.values()) stmt.finalize();
        this.#cache.clear();
    }
    run(sql: string, ...args: Native[]): { changes: number; lastInsertRowid: number | bigint } {
        if (sql === "") throw new Error("SQL string mustn't be blank");
        let changes = 0;
        let lastInsertRowid: number | bigint = 0;
        let first = true;
        do {
            const compiled = this.#compile(sql);
            if (!compiled) {
                if (first) throw new Error("Query contained no valid SQL statement; likely empty query.");
                break;
            }
            const stmt = new Statement(this.#connection, compiled, first ? args : []);
            try { const result = stmt.run(); changes += result.changes; lastInsertRowid = result.lastInsertRowid; }
            finally { stmt.finalize(); }
            sql = compiled[1];
            first = false;
        } while (sql.length !== 0);
        return { changes, lastInsertRowid };
    }
    exec(sql: string, ...args: Native[]) { return this.run(sql, ...args); }
    transaction<T extends (...args: Native[]) => Native>(fn: T): T & { default: T; deferred: T; immediate: T; exclusive: T; database: Database } {
        if (typeof fn !== "function") throw new TypeError("Expected a function");
        const db = this;
        const wrap = (begin: string) => function(this: Native, ...args: Native[]) {
            const point = db.inTransaction ? `bun_tx_${++db.#savepoint}` : null;
            db.run(point ? `SAVEPOINT ${point}` : begin);
            try {
                const result = fn.apply(this, args);
                db.run(point ? `RELEASE ${point}` : "COMMIT");
                return result;
            } catch (error) {
                if (db.inTransaction) {
                    if (point) { db.run(`ROLLBACK TO ${point}`); db.run(`RELEASE ${point}`); }
                    else db.run("ROLLBACK");
                }
                throw error;
            }
        };
        const variants: Native = { default: wrap("BEGIN"), deferred: wrap("BEGIN DEFERRED"), immediate: wrap("BEGIN IMMEDIATE"), exclusive: wrap("BEGIN EXCLUSIVE"), database: db };
        for (const mode of ["default", "deferred", "immediate", "exclusive"]) Object.assign(variants[mode], variants);
        return variants.default;
    }
    serialize(): Uint8Array { try { return Buffer.from(this.#db().serialize()); } catch (e) { failed(e); } }
    close(): void {
        if (!this.#connection.db) return;
        this.clearQueryCache();
        this.#connection.db.close();
        this.#connection.db = null;
    }
    [Symbol.dispose](): void { this.close(); }
}

export default Database;
