// RUN: %s
// STDOUT: ../ok.out

import { SQL, postgres, sql as defaultSQL } from "bun";
import { strict as assert } from "node:assert";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

assert.equal(defaultSQL, postgres);
assert.equal(Bun.sql, defaultSQL);
const dir = mkdtempSync(join(tmpdir(), "x2-bun-sql-"));
const db = new SQL(":memory:", { safeIntegers: true, strict: true, transform: SQL.camel });
try {
    await db`create table task (id integer primary key, task_name text)`;
    const put = db`insert into ${db("task")} ${db([{ id: 1, taskName: "one" }, { id: 2, taskName: "two' --" }])} returning id`;
    assert.ok(put instanceof Promise);
    assert.deepEqual([...(await db`select id from task`)], []);
    const inserted = await put.values();
    assert.deepEqual([...inserted], [[1n], [2n]]);
    assert.equal(inserted.command, "INSERT");
    assert.equal(inserted.affectedRows, 2);
    assert.equal(inserted.lastInsertRowid, 2n);
    assert.equal((await put), inserted);

    const filter = db`id IN ${db([1, 2])}`;
    const rows = await db`select task_name from task where ${filter} and id <> ${3} order by id`;
    assert.deepEqual([...rows], [{ taskName: "one" }, { taskName: "two' --" }]);
    assert.deepEqual([...(await db.unsafe("select :name as name", { name: "named", ":name": "strict uses the bare key" }))], [{ name: "named" }]);

    const file = join(dir, "bound.sql");
    writeFileSync(file, "select task_name from task where id = ?");
    assert.deepEqual([...(await db.file(file, [1]))], [{ taskName: "one" }]);
    const raw = await db`select 1, 1.0, x'00ff', 'text', null`.raw();
    const [integer, float, blob, text, nil] = raw[0];
    assert.equal(new DataView(integer.buffer, integer.byteOffset, integer.byteLength).getBigInt64(0, true), 1n);
    assert.equal(new DataView(float.buffer, float.byteOffset, float.byteLength).getFloat64(0, true), 1);
    assert.deepEqual([...blob], [0, 255]);
    assert.equal(new TextDecoder().decode(text), "text");
    assert.equal(nil, null);

    const rollback = new Error("roll back the savepoint only");
    const committed = await db.begin("IMMEDIATE", async tx => {
        await tx`insert into task values (3, 'outer')`;
        await assert.rejects(tx.savepoint("inner", async sp => {
            await sp`insert into task values (4, 'inner')`;
            throw rollback;
        }), error => error === rollback);
        return tx`select id from task order by id`.values();
    });
    assert.deepEqual([...committed], [[1n], [2n], [3n]]);
    assert.equal(committed.command, "SELECT");
    await db.unsafe("create table audit (task_id integer); create trigger audited after insert on task begin insert into audit values (new.id); end");
    const audited = await db`insert into task values (5, 'audited')`;
    assert.equal(audited.affectedRows, 1);
    assert.deepEqual([...(await db`select task_id from audit`.values())], [[5n]]);

    await db`pragma foreign_keys = ON`;
    await db`create table dependency (parent integer references task(id) deferrable initially deferred)`;
    await assert.rejects(db.begin(tx => tx`insert into dependency values (99)`), { code: "SQLITE_CONSTRAINT_FOREIGNKEY" });
    await db.begin(tx => tx`insert into dependency values (3)`);
    assert.deepEqual([...(await db`select parent from dependency`.values())], [[3n]]);
    await assert.rejects(db.unsafe("select missing_column from task"), { name: "SQLiteError", code: "SQLITE_ERROR" });
    await assert.rejects(db`insert into task values (9, 'cancelled')`.cancel(), { code: "ERR_SQLITE_QUERY_CANCELLED" });
    assert.deepEqual([...(await db`select id from task where id = 9`)], []);

    const started = Promise.withResolvers<void>();
    const parked = Promise.withResolvers<void>();
    const transaction = db.begin(async () => {
        started.resolve();
        await parked.promise;
    });
    await started.promise;
    const refused = assert.rejects(transaction, { code: "ERR_SQLITE_CONNECTION_CLOSED" });
    await db.close();
    try { await refused; }
    finally { parked.resolve(); }
} finally {
    await db.close();
    rmSync(dir, { recursive: true, force: true });
}
await assert.rejects(db`select 1`, { code: "ERR_SQLITE_CONNECTION_CLOSED" });
console.log("ok");
