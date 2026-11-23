// bun:test — Bun's test framework module (jest.rs `create_test_module`): the scope functions
// and hooks of the runner, `expect` and `expectTypeOf`, mock functions and fake timers, and
// the `jest`/`vi` compatibility objects. `x2 test` (internal:bun/test/cli) runs the files.

import {
    describe,
    hook,
    setDefaultTimeout as setDefaultTimeoutImpl,
    test,
    xdescribe,
    xtest,
} from "internal:bun/test/collect";
import { expect } from "internal:bun/test/expect";
import { expectTypeOf } from "internal:bun/test/expect-type";
import { clearAllMocks, mock, moduleMock, resetAllMocks, restoreAllMocks, spyOn } from "internal:bun/test/mock";
import {
    advanceTimersByTime,
    advanceTimersToNextTimer,
    clearAllTimers,
    getTimerCount,
    isFakeTimers,
    now,
    runAllTimers,
    runOnlyPendingTimers,
    setSystemTime,
    useFakeTimers,
    useRealTimers,
} from "internal:bun/test/timers";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const beforeAll = hook("beforeAll");
const beforeEach = hook("beforeEach");
const afterEach = hook("afterEach");
const afterAll = hook("afterAll");
const onTestFinished = hook("onTestFinished");

/** `setDefaultTimeout(ms)`. */
const setDefaultTimeout = function setDefaultTimeout(timeout: Dynamic) {
    return setDefaultTimeoutImpl(timeout);
};

/** `jest.setTimeout(ms)`: the same behavior under the name `setTimeout`. */
const jestSetTimeout = { setTimeout: (timeout: Dynamic) => setDefaultTimeoutImpl(timeout) }.setTimeout;

/** `jest` (jest.rs `create_mock_objects`), in Bun's property order. */
const jest: Dynamic = {
    fn: mock,
    mock: moduleMock,
    spyOn,
    restoreAllMocks,
    clearAllMocks,
    resetAllMocks,
    setSystemTime,
    now,
    setTimeout: jestSetTimeout,
    useFakeTimers,
    useRealTimers,
    advanceTimersToNextTimer,
    advanceTimersByTime,
    runOnlyPendingTimers,
    runAllTimers,
    getTimerCount,
    clearAllTimers,
    isFakeTimers,
};

/** `vi`, in Bun's property order. */
const vi: Dynamic = {
    fn: mock,
    mock: moduleMock,
    spyOn,
    restoreAllMocks,
    resetAllMocks,
    clearAllMocks,
    useFakeTimers,
    useRealTimers,
    advanceTimersToNextTimer,
    advanceTimersByTime,
    runOnlyPendingTimers,
    runAllTimers,
    getTimerCount,
    clearAllTimers,
    isFakeTimers,
};

const it = test;
const xit = xtest;

export {
    afterAll,
    afterEach,
    beforeAll,
    beforeEach,
    describe,
    expect,
    expectTypeOf,
    it,
    jest,
    mock,
    onTestFinished,
    setDefaultTimeout,
    setSystemTime,
    spyOn,
    test,
    vi,
    xdescribe,
    xit,
    xtest,
};

export default {
    test,
    it,
    xtest,
    xit,
    describe,
    xdescribe,
    beforeEach,
    beforeAll,
    afterAll,
    afterEach,
    onTestFinished,
    setDefaultTimeout,
    expect,
    expectTypeOf,
    setSystemTime,
    mock,
    jest,
    spyOn,
    vi,
};
