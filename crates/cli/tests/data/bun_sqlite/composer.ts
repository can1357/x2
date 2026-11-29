// RUN: %s
// STDOUT: ../ok.out

import Database, { SQLiteError } from "bun:sqlite";
import { mkdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

function equal(actual: unknown, expected: unknown) {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
        throw new Error(`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
}
function rejects(fn: () => unknown, message: string, code?: string) {
    try { fn(); } catch (e) {
        if (!e.message.includes(message) || (code && (!(e instanceof SQLiteError) || e.code !== code))) throw e;
        return;
    }
    throw new Error("missing exception: " + message);
}

const dir = join(tmpdir(), `x2-composer-${process.pid}-${Date.now()}`);
mkdirSync(dir);
const path = join(dir, "session #1?.db");
try {
    const db = new Database(path, { strict: true });
    db.run(`PRAGMA journal_mode=WAL;
        PRAGMA synchronous=NORMAL;
        CREATE TABLE entries (project TEXT NOT NULL, kind TEXT NOT NULL, value TEXT NOT NULL,
            PRIMARY KEY (project, kind)) WITHOUT ROWID;`);
    const version = db.query("PRAGMA user_version");
    equal(version.get(), { user_version: 0 });
    equal(db.query("PRAGMA user_version") === version, true);
    db.run("PRAGMA user_version=1");
    const insert = db.prepare("INSERT INTO entries VALUES (?, ?, ?) ON CONFLICT(project,kind) DO UPDATE SET value=excluded.value WHERE value IS NOT excluded.value");
    const select = db.prepare("SELECT project,kind,value FROM entries WHERE project IN (?, ?) ORDER BY project");
    const ui = JSON.stringify({ theme: "dark", project: "'; -- $name\n" });
    const write = db.transaction((project: string) => {
        equal(db.inTransaction, true);
        equal(insert.run(project, "ui", ui).changes, 1);
        equal(insert.run("", "ui", ui).changes, 1);
        return 27;
    });
    equal(write("/src"), 27);
    equal(db.inTransaction, false);
    equal(insert.run("/src", "ui", ui).changes, 0);
    equal(select.all("/src", ""), [{project:"",kind:"ui",value:ui}, {project:"/src",kind:"ui",value:ui}]);
    rejects(db.transaction(() => {
        insert.run("lost", "ui", "1");
        throw new Error("abort transaction");
    }), "abort transaction");
    db.transaction(() => {
        rejects(db.transaction(() => { insert.run("also lost", "ui", "2"); throw new Error("abort nested"); }), "abort nested");
        equal(db.inTransaction, true);
        insert.run("/kept", "status", "ready");
    }).immediate();
    equal(select.values("lost", "also lost"), []);
    equal(select.get("/kept", "nobody"), {project:"/kept",kind:"status",value:"ready"});
    equal(select.get("nobody", "nobody"), null);
    const mixed = db.prepare("SELECT ':ignored; ?' AS literal, :key, $key, @key, ?4, :key /* ?8 */");
    equal(mixed.values({":key":1, "$key":2, "@key":3, "?4":4}), [[":ignored; ?",1,2,3,4,1]]);
    equal(mixed.values([5,6,7,8]), [[":ignored; ?",5,6,7,8,5]]);
    equal(mixed.values(), [[":ignored; ?",5,6,7,8,5]]);
    rejects(() => mixed.get({key: 1}), 'Missing parameter "?4"');
    rejects(() => mixed.get(1,2), "expected 4 values");
    rejects(() => db.prepare("SELECT * FROM missing_table"), "no such table", "SQLITE_ERROR");
    rejects(() => db.run("INSERT INTO entries VALUES ('','ui','bad')"), "UNIQUE constraint failed", "SQLITE_CONSTRAINT_PRIMARYKEY");
    equal(Array.from(db.query("SELECT ? AS b").get(new Uint8Array([0,255,100])).b), [0,255,100]);
    const rows = db.query("SELECT project FROM entries ORDER BY project");
    equal(Array.from(rows.iterate()), [{project:""},{project:"/kept"},{project:"/src"}]);
    const layout = db.prepare('select * from entries where 0');
    equal(layout.columnNames, ['project','kind','value']);
    db.run('alter table entries add column extra text');
    equal(layout.all(), []);
    equal(layout.columnNames, ['project','kind','value','extra']);
    db.run('alter table entries rename column extra to more');
    layout.get();
    equal(layout.columnNames, ['project','kind','value','more']);
    const aliases = db.query('select 1 as "__proto__", 2 as x, 3 as x');
    const row = aliases.get();
    equal(Object.keys(row), ['__proto__', 'x']);
    equal([row.__proto__,row.x], [1,3]);
    const types = db.query("select 9223372036854775807 as i, 1.0 as f, null as n, x'' as b");
    types.safeIntegers(true);
    const typed = types.get();
    equal([String(typed.i), typeof typed.i, typeof typed.f, typed.n, typed.b instanceof Uint8Array],
        ['9223372036854775807','bigint','number',null,true]);
    const returned = db.prepare("update entries set more = 'm' returning more");
    equal(returned.get(), {more:'m'});
    equal(returned.values(), [['m'],['m'],['m']]);
    const invalidText = db.prepare("select cast(? as text) as v");
    rejects(() => invalidText.get(new Uint8Array([255])), 'decode');
    equal(invalidText.get('valid'), {v:'valid'});
    const iter = rows.iterate();
    iter.next();
    rejects(() => rows.get(), 'unavailable');
    iter.return();
    equal(rows.get(), {project:''});
    insert.finalize(); select.finalize(); db.close();
    const ro = new Database(path, {readonly:true,create:false});
    equal(ro.query("PRAGMA user_version").get(), {user_version:1});
    equal(ro.query("SELECT value FROM entries WHERE project=?").get("/src"), {value:ui});
    rejects(() => ro.run("DELETE FROM entries"), "readonly", "SQLITE_READONLY");
    ro.close();
    rejects(() => new Database(join(dir,"absent"), {create:false}), "unable to open", "SQLITE_CANTOPEN");
} finally { rmSync(dir, {recursive:true,force:true}); }
console.log("ok");
