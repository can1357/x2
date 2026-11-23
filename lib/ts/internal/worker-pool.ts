// Blocking Python I/O releases the interpreter lock. Run it off the JS host thread,
// and settle requests through the submitting host's cross-thread Promise inbox.

import { start_new_thread } from "py:_thread";
import { tuple } from "py:builtins";
import { holdWork, releaseWork } from "internal:loop";

type Request = {
    next: Request | null;
    run: () => void;
    reject: (reason: unknown) => void;
};

const CONCURRENCY = 4;
const NO_ARGS = tuple([]);
let first: Request | null = null;
let last: Request | null = null;
let active = 0;

function take(): Request | null {
    const request = first;
    if (request !== null) {
        first = request.next;
        if (first === null) last = null;
        request.next = null;
    }
    return request;
}

function drain(): void {
    try {
        for (let request = take(); request !== null; request = take()) request.run();
    } finally {
        active -= 1;
        if (first !== null) startWorker();
    }
}

function startWorker(): void {
    if (active >= CONCURRENCY) return;
    active += 1;
    try {
        start_new_thread(drain, NO_ARGS);
    } catch (error) {
        active -= 1;
        if (active === 0) {
            for (let request = take(); request !== null; request = take()) request.reject(error);
        }
    }
}

/** Runs a blocking operation on a worker, keeping its originating host alive until completion. */
export function submitWork<T>(operation: () => T): Promise<T> {
    const { promise, resolve, reject } = Promise.withResolvers<T>();
    const completed = promise.then(
        value => { releaseWork(); return value; },
        error => { releaseWork(); throw error; },
    );
    const request: Request = {
        next: null,
        reject,
        run() {
            let completed = false;
            try {
                const value = operation();
                resolve(value);
                completed = true;
            } catch (error) {
                reject(error);
                completed = true;
            } finally {
                if (!completed) reject(new Error("Filesystem worker stopped before posting completion"));
            }
        },
    };
    holdWork();
    if (last === null) first = request;
    else last.next = request;
    last = request;
    startWorker();
    return completed;
}
