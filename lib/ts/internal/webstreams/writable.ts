// internal:webstreams/writable — WHATWG Streams' writable side: `WritableStream`, its default
// writer and controller. The abstract operations are exported for `pipeTo` and the transform
// streams.

import {
	type Deferred,
	type Dynamic,
	Queue,
	SizedQueue,
	deferred,
	defineInspect,
	illegalConstructor,
	invalidState,
	invalidThis,
	markHandled,
	promiseCall,
	rejected,
	uponPromise,
	webidl,
	wrongReceiver,
} from "internal:webstreams/util";
import { extractHighWaterMark, extractSizeAlgorithm, type SizeAlgorithm } from "internal:webstreams/strategies";

const CREATE = Symbol("create");

/** The close sentinel queued behind the chunks (`close()`'s "close" record). */
const CLOSE_SENTINEL = Symbol("close");

type PendingAbort = {
	promise: Deferred<undefined>;
	reason: unknown;
	wasAlreadyErroring: boolean;
};

export class WritableStreamInternal {
	state: "writable" | "closed" | "erroring" | "errored" = "writable";
	storedError: unknown = undefined;
	writer: WriterInternal | undefined = undefined;
	controller!: WritableControllerInternal;
	inFlightWriteRequest: Deferred<undefined> | undefined = undefined;
	closeRequest: Deferred<undefined> | undefined = undefined;
	inFlightCloseRequest: Deferred<undefined> | undefined = undefined;
	pendingAbortRequest: PendingAbort | undefined = undefined;
	writeRequests = new Queue<Deferred<undefined>>();
	backpressure = false;
	object!: WritableStream;
}

export class WriterInternal {
	stream: WritableStreamInternal | undefined = undefined;
	ready: Deferred<undefined> = deferred<undefined>();
	closed: Deferred<undefined> = deferred<undefined>();
	object!: WritableStreamDefaultWriter;
}

export class WritableControllerInternal {
	stream!: WritableStreamInternal;
	queue = new SizedQueue();
	started = false;
	strategySize: SizeAlgorithm | undefined = undefined;
	strategyHWM = 1;
	abortController: AbortController = new AbortController();
	writeAlgorithm: ((chunk: unknown) => Promise<unknown>) | undefined = undefined;
	closeAlgorithm: (() => Promise<unknown>) | undefined = undefined;
	abortAlgorithm: ((reason: unknown) => Promise<unknown>) | undefined = undefined;
	object!: WritableStreamDefaultController;
}

let streamOf: (value: unknown) => WritableStreamInternal | undefined;
let writerOf: (value: unknown) => WriterInternal | undefined;
let controllerOf: (value: unknown) => WritableControllerInternal | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** The internal record of a `WritableStream`, or `undefined` for anything else. */
export function writableInternal(value: unknown): WritableStreamInternal | undefined {
	return streamOf(value);
}

/** Whether `value` is a `WritableStream`. */
export function isWritableStream(value: unknown): value is WritableStream {
	return streamOf(value) !== undefined;
}

export class WritableStream {
	#s: WritableStreamInternal;

	static {
		streamOf = (value) => (isObject(value) && #s in value ? value.#s : undefined);
	}

	constructor(underlyingSink: Dynamic = undefined, strategy: Dynamic = undefined) {
		if (underlyingSink === CREATE) {
			this.#s = strategy as WritableStreamInternal;
			this.#s.object = this;
			return;
		}
		const stream = new WritableStreamInternal();
		stream.object = this;
		this.#s = stream;
		const sink = underlyingSink === undefined ? null : underlyingSink;
		if (sink !== null && typeof sink !== "object" && typeof sink !== "function") {
			throw new TypeError("WritableStream constructor takes an object as its first argument");
		}
		const init = strategy === undefined ? {} : strategy;
		if (init === null || (typeof init !== "object" && typeof init !== "function")) {
			throw new TypeError("WritableStream constructor takes an object as its second argument, if any");
		}
		const start = sink === null ? undefined : sink.start;
		const write = sink === null ? undefined : sink.write;
		const close = sink === null ? undefined : sink.close;
		const abort = sink === null ? undefined : sink.abort;
		const type = sink === null ? undefined : sink.type;
		if (type !== undefined) throw new RangeError("The underlying sink's 'type' property is reserved and must not be present");
		if (start !== undefined && typeof start !== "function") throw new TypeError("The underlying sink's 'start' property must be a function");
		if (write !== undefined && typeof write !== "function") throw new TypeError("The underlying sink's 'write' property must be a function");
		if (close !== undefined && typeof close !== "function") throw new TypeError("The underlying sink's 'close' property must be a function");
		if (abort !== undefined && typeof abort !== "function") throw new TypeError("The underlying sink's 'abort' property must be a function");
		const size = extractSizeAlgorithm(init);
		const highWaterMark = extractHighWaterMark(init, 1);
		const controller = new WritableControllerInternal();
		new WritableStreamDefaultController(CREATE, controller);
		setUpWritableController(
			stream,
			controller,
			() => (start === undefined ? undefined : start.call(sink, controller.object)),
			(chunk) => promiseCall(write, sink, chunk, controller.object),
			() => promiseCall(close, sink),
			(reason) => promiseCall(abort, sink, reason),
			highWaterMark,
			size,
		);
	}

	get locked(): boolean {
		const stream = streamOf(this);
		if (stream === undefined) throw invalidThis("WritableStream");
		return stream.writer !== undefined;
	}

	abort(reason: unknown = undefined): Promise<undefined> {
		const stream = streamOf(this);
		if (stream === undefined) return rejected(wrongReceiver("WritableStream", "abort"));
		if (stream.writer !== undefined) return rejected(invalidState("Cannot abort a locked WritableStream"));
		return writableStreamAbort(stream, reason);
	}

	close(): Promise<undefined> {
		const stream = streamOf(this);
		if (stream === undefined) return rejected(wrongReceiver("WritableStream", "close"));
		if (stream.writer !== undefined) return rejected(invalidState("Cannot close a locked WritableStream"));
		if (writableStreamCloseQueuedOrInFlight(stream)) return rejected(invalidState("Cannot close an already closing WritableStream"));
		return writableStreamClose(stream);
	}

	getWriter(): WritableStreamDefaultWriter {
		const stream = streamOf(this);
		if (stream === undefined) throw wrongReceiver("WritableStream", "getWriter");
		return acquireWritableStreamDefaultWriter(stream).object;
	}
}

/** `CreateWritableStream`: a stream driven by algorithms (the transform streams' writable side). */
export function createWritableStream(
	startAlgorithm: () => unknown,
	writeAlgorithm: (chunk: unknown) => Promise<unknown>,
	closeAlgorithm: () => Promise<unknown>,
	abortAlgorithm: (reason: unknown) => Promise<unknown>,
	highWaterMark = 1,
	sizeAlgorithm: SizeAlgorithm | undefined = undefined,
): WritableStreamInternal {
	const stream = new WritableStreamInternal();
	new WritableStream(CREATE, stream);
	const controller = new WritableControllerInternal();
	new WritableStreamDefaultController(CREATE, controller);
	setUpWritableController(stream, controller, startAlgorithm, writeAlgorithm, closeAlgorithm, abortAlgorithm, highWaterMark, sizeAlgorithm);
	return stream;
}

export function isWritableStreamLocked(stream: WritableStreamInternal): boolean {
	return stream.writer !== undefined;
}

export function acquireWritableStreamDefaultWriter(stream: WritableStreamInternal): WriterInternal {
	const writer = new WriterInternal();
	new WritableStreamDefaultWriter(CREATE, writer);
	setUpWriter(writer, stream);
	return writer;
}

export function writableStreamAbort(stream: WritableStreamInternal, reason: unknown): Promise<undefined> {
	if (stream.state === "closed" || stream.state === "errored") return Promise.resolve(undefined);
	stream.controller.abortController.abort(reason);
	const state = stream.state as string;
	if (state === "closed" || state === "errored") return Promise.resolve(undefined);
	if (stream.pendingAbortRequest !== undefined) return stream.pendingAbortRequest.promise.promise;
	let wasAlreadyErroring = false;
	let abortReason = reason;
	if (state === "erroring") {
		wasAlreadyErroring = true;
		abortReason = undefined;
	}
	const promise = deferred<undefined>();
	stream.pendingAbortRequest = { promise, reason: abortReason, wasAlreadyErroring };
	if (!wasAlreadyErroring) writableStreamStartErroring(stream, abortReason);
	return promise.promise;
}

export function writableStreamClose(stream: WritableStreamInternal): Promise<undefined> {
	const state = stream.state;
	if (state === "closed" || state === "errored") {
		return rejected(invalidState("Cannot close a WritableStream that is closed or errored"));
	}
	const promise = deferred<undefined>();
	stream.closeRequest = promise;
	const writer = stream.writer;
	if (writer !== undefined && stream.backpressure && state === "writable") writer.ready.resolve(undefined);
	writableControllerClose(stream.controller);
	return promise.promise;
}

function writableStreamAddWriteRequest(stream: WritableStreamInternal): Promise<undefined> {
	const promise = deferred<undefined>();
	stream.writeRequests.push(promise);
	return promise.promise;
}

function writableStreamDealWithRejection(stream: WritableStreamInternal, error: unknown): void {
	if (stream.state === "writable") {
		writableStreamStartErroring(stream, error);
		return;
	}
	writableStreamFinishErroring(stream);
}

function writableStreamStartErroring(stream: WritableStreamInternal, reason: unknown): void {
	const controller = stream.controller;
	stream.state = "erroring";
	stream.storedError = reason;
	const writer = stream.writer;
	if (writer !== undefined) writerEnsureReadyPromiseRejected(writer, reason);
	if (!writableStreamHasOperationMarkedInFlight(stream) && controller.started) writableStreamFinishErroring(stream);
}

function writableStreamFinishErroring(stream: WritableStreamInternal): void {
	stream.state = "errored";
	stream.controller.queue.reset();
	const storedError = stream.storedError;
	const requests = stream.writeRequests;
	stream.writeRequests = new Queue();
	while (requests.length > 0) requests.shift().reject(storedError);
	const abortRequest = stream.pendingAbortRequest;
	if (abortRequest === undefined) {
		writableStreamRejectCloseAndClosedPromiseIfNeeded(stream);
		return;
	}
	stream.pendingAbortRequest = undefined;
	if (abortRequest.wasAlreadyErroring) {
		abortRequest.promise.reject(storedError);
		writableStreamRejectCloseAndClosedPromiseIfNeeded(stream);
		return;
	}
	const controller = stream.controller;
	const abort = controller.abortAlgorithm;
	writableControllerClearAlgorithms(controller);
	const promise = abort === undefined ? Promise.resolve(undefined) : abort(abortRequest.reason);
	uponPromise(
		promise,
		() => {
			abortRequest.promise.resolve(undefined);
			writableStreamRejectCloseAndClosedPromiseIfNeeded(stream);
		},
		(reason) => {
			abortRequest.promise.reject(reason);
			writableStreamRejectCloseAndClosedPromiseIfNeeded(stream);
		},
	);
}

function writableStreamFinishInFlightWrite(stream: WritableStreamInternal): void {
	(stream.inFlightWriteRequest as Deferred<undefined>).resolve(undefined);
	stream.inFlightWriteRequest = undefined;
}

function writableStreamFinishInFlightWriteWithError(stream: WritableStreamInternal, error: unknown): void {
	(stream.inFlightWriteRequest as Deferred<undefined>).reject(error);
	stream.inFlightWriteRequest = undefined;
	writableStreamDealWithRejection(stream, error);
}

function writableStreamFinishInFlightClose(stream: WritableStreamInternal): void {
	(stream.inFlightCloseRequest as Deferred<undefined>).resolve(undefined);
	stream.inFlightCloseRequest = undefined;
	if (stream.state === "erroring") {
		stream.storedError = undefined;
		if (stream.pendingAbortRequest !== undefined) {
			stream.pendingAbortRequest.promise.resolve(undefined);
			stream.pendingAbortRequest = undefined;
		}
	}
	stream.state = "closed";
	const writer = stream.writer;
	if (writer !== undefined) writer.closed.resolve(undefined);
}

function writableStreamFinishInFlightCloseWithError(stream: WritableStreamInternal, error: unknown): void {
	(stream.inFlightCloseRequest as Deferred<undefined>).reject(error);
	stream.inFlightCloseRequest = undefined;
	if (stream.pendingAbortRequest !== undefined) {
		stream.pendingAbortRequest.promise.reject(error);
		stream.pendingAbortRequest = undefined;
	}
	writableStreamDealWithRejection(stream, error);
}

export function writableStreamCloseQueuedOrInFlight(stream: WritableStreamInternal): boolean {
	return stream.closeRequest !== undefined || stream.inFlightCloseRequest !== undefined;
}

function writableStreamHasOperationMarkedInFlight(stream: WritableStreamInternal): boolean {
	return stream.inFlightWriteRequest !== undefined || stream.inFlightCloseRequest !== undefined;
}

function writableStreamMarkCloseRequestInFlight(stream: WritableStreamInternal): void {
	stream.inFlightCloseRequest = stream.closeRequest;
	stream.closeRequest = undefined;
}

function writableStreamMarkFirstWriteRequestInFlight(stream: WritableStreamInternal): void {
	stream.inFlightWriteRequest = stream.writeRequests.shift();
}

function writableStreamRejectCloseAndClosedPromiseIfNeeded(stream: WritableStreamInternal): void {
	if (stream.closeRequest !== undefined) {
		stream.closeRequest.reject(stream.storedError);
		stream.closeRequest = undefined;
	}
	const writer = stream.writer;
	if (writer !== undefined) {
		writer.closed.reject(stream.storedError);
		markHandled(writer.closed.promise);
	}
}

export function writableStreamUpdateBackpressure(stream: WritableStreamInternal, backpressure: boolean): void {
	const writer = stream.writer;
	if (writer !== undefined && backpressure !== stream.backpressure) {
		if (backpressure) writer.ready = deferred();
		else writer.ready.resolve(undefined);
	}
	stream.backpressure = backpressure;
}

// ---------------------------------------------------------------------------------------
// WritableStreamDefaultWriter.
// ---------------------------------------------------------------------------------------

function setUpWriter(writer: WriterInternal, stream: WritableStreamInternal): void {
	if (stream.writer !== undefined) throw invalidState("WritableStream is locked");
	writer.stream = stream;
	stream.writer = writer;
	const state = stream.state;
	writer.ready = deferred();
	writer.closed = deferred();
	if (state === "writable") {
		if (!writableStreamCloseQueuedOrInFlight(stream) && stream.backpressure) {
			// ready stays pending.
		} else {
			writer.ready.resolve(undefined);
		}
	} else if (state === "erroring") {
		writer.ready.reject(stream.storedError);
		markHandled(writer.ready.promise);
	} else if (state === "closed") {
		writer.ready.resolve(undefined);
		writer.closed.resolve(undefined);
	} else {
		const storedError = stream.storedError;
		writer.ready.reject(storedError);
		markHandled(writer.ready.promise);
		writer.closed.reject(storedError);
		markHandled(writer.closed.promise);
	}
}

function writerAbort(writer: WriterInternal, reason: unknown): Promise<undefined> {
	return writableStreamAbort(writer.stream as WritableStreamInternal, reason);
}

function writerClose(writer: WriterInternal): Promise<undefined> {
	return writableStreamClose(writer.stream as WritableStreamInternal);
}

export function writableStreamDefaultWriterCloseWithErrorPropagation(writer: WriterInternal): Promise<undefined> {
	const stream = writer.stream as WritableStreamInternal;
	const state = stream.state;
	if (writableStreamCloseQueuedOrInFlight(stream) || state === "closed") return Promise.resolve(undefined);
	if (state === "errored") return Promise.reject(stream.storedError);
	return writerClose(writer);
}

function writerEnsureClosedPromiseRejected(writer: WriterInternal, error: unknown): void {
	if (writer.closed.settled) writer.closed = deferred();
	writer.closed.reject(error);
	markHandled(writer.closed.promise);
}

function writerEnsureReadyPromiseRejected(writer: WriterInternal, error: unknown): void {
	if (writer.ready.settled) writer.ready = deferred();
	writer.ready.reject(error);
	markHandled(writer.ready.promise);
}

function writerGetDesiredSize(writer: WriterInternal): number | null {
	const stream = writer.stream as WritableStreamInternal;
	const state = stream.state;
	if (state === "errored" || state === "erroring") return null;
	if (state === "closed") return 0;
	return writableControllerGetDesiredSize(stream.controller);
}

export function writableStreamDefaultWriterRelease(writer: WriterInternal): void {
	const stream = writer.stream as WritableStreamInternal;
	const releasedError = invalidState("Writer has been released");
	writerEnsureReadyPromiseRejected(writer, releasedError);
	writerEnsureClosedPromiseRejected(writer, releasedError);
	stream.writer = undefined;
	writer.stream = undefined;
}

export function writableStreamDefaultWriterWrite(writer: WriterInternal, chunk: unknown): Promise<undefined> {
	const stream = writer.stream as WritableStreamInternal;
	const controller = stream.controller;
	const chunkSize = writableControllerGetChunkSize(controller, chunk);
	if (stream !== writer.stream) return rejected(invalidState("Writer is not bound to a WritableStream"));
	const state = stream.state;
	if (state === "errored") return rejected(stream.storedError);
	if (writableStreamCloseQueuedOrInFlight(stream) || state === "closed") {
		return rejected(new TypeError("Cannot write to a WritableStream that is closing or closed"));
	}
	if (state === "erroring") return rejected(stream.storedError);
	const promise = writableStreamAddWriteRequest(stream);
	writableControllerWrite(controller, chunk, chunkSize);
	return promise;
}

export class WritableStreamDefaultWriter {
	#w: WriterInternal;

	static {
		writerOf = (value) => (isObject(value) && #w in value ? value.#w : undefined);
	}

	constructor(stream: Dynamic) {
		if (stream === CREATE) {
			this.#w = arguments[1] as WriterInternal;
			this.#w.object = this;
			return;
		}
		const internal = streamOf(stream);
		if (internal === undefined) throw new TypeError("WritableStreamDefaultWriter constructor requires a WritableStream as its first argument");
		const writer = new WriterInternal();
		writer.object = this;
		this.#w = writer;
		setUpWriter(writer, internal);
	}

	get closed(): Promise<undefined> {
		const writer = writerOf(this);
		if (writer === undefined) return rejected(invalidThis("WritableStreamDefaultWriter"));
		return writer.closed.promise;
	}

	get desiredSize(): number | null {
		const writer = writerOf(this);
		if (writer === undefined) throw invalidThis("WritableStreamDefaultWriter");
		if (writer.stream === undefined) throw invalidState("Writer is not bound to a WritableStream");
		return writerGetDesiredSize(writer);
	}

	get ready(): Promise<undefined> {
		const writer = writerOf(this);
		if (writer === undefined) return rejected(invalidThis("WritableStreamDefaultWriter"));
		return writer.ready.promise;
	}

	abort(reason: unknown = undefined): Promise<undefined> {
		const writer = writerOf(this);
		if (writer === undefined) return rejected(wrongReceiver("WritableStreamDefaultWriter", "abort"));
		if (writer.stream === undefined) return rejected(invalidState("Writer is not bound to a WritableStream"));
		return writerAbort(writer, reason);
	}

	close(): Promise<undefined> {
		const writer = writerOf(this);
		if (writer === undefined) return rejected(wrongReceiver("WritableStreamDefaultWriter", "close"));
		const stream = writer.stream;
		if (stream === undefined) return rejected(invalidState("Writer is not bound to a WritableStream"));
		if (writableStreamCloseQueuedOrInFlight(stream)) return rejected(invalidState("Cannot close an already closing WritableStream"));
		return writerClose(writer);
	}

	releaseLock(): void {
		const writer = writerOf(this);
		if (writer === undefined) throw wrongReceiver("WritableStreamDefaultWriter", "releaseLock");
		if (writer.stream === undefined) return;
		writableStreamDefaultWriterRelease(writer);
	}

	write(chunk: unknown = undefined): Promise<undefined> {
		const writer = writerOf(this);
		if (writer === undefined) return rejected(wrongReceiver("WritableStreamDefaultWriter", "write"));
		if (writer.stream === undefined) return rejected(invalidState("Writer is not bound to a WritableStream"));
		return writableStreamDefaultWriterWrite(writer, chunk);
	}
}

// ---------------------------------------------------------------------------------------
// WritableStreamDefaultController.
// ---------------------------------------------------------------------------------------

export class WritableStreamDefaultController {
	#c: WritableControllerInternal;

	static {
		controllerOf = (value) => (isObject(value) && #c in value ? value.#c : undefined);
	}

	constructor(token: unknown = undefined) {
		if (token !== CREATE) throw illegalConstructor();
		this.#c = arguments[1] as WritableControllerInternal;
		this.#c.object = this;
	}

	get signal(): AbortSignal {
		const controller = controllerOf(this);
		if (controller === undefined) throw invalidThis("WritableStreamDefaultController");
		return controller.abortController.signal;
	}

	error(error: unknown = undefined): void {
		const controller = controllerOf(this);
		if (controller === undefined) throw wrongReceiver("WritableStreamDefaultController", "error");
		if (controller.stream.state !== "writable") return;
		writableControllerError(controller, error);
	}
}

function setUpWritableController(
	stream: WritableStreamInternal,
	controller: WritableControllerInternal,
	startAlgorithm: () => unknown,
	writeAlgorithm: (chunk: unknown) => Promise<unknown>,
	closeAlgorithm: () => Promise<unknown>,
	abortAlgorithm: (reason: unknown) => Promise<unknown>,
	highWaterMark: number,
	sizeAlgorithm: SizeAlgorithm | undefined,
): void {
	controller.stream = stream;
	stream.controller = controller;
	controller.queue.reset();
	controller.abortController = new AbortController();
	controller.started = false;
	controller.strategySize = sizeAlgorithm;
	controller.strategyHWM = highWaterMark;
	controller.writeAlgorithm = writeAlgorithm;
	controller.closeAlgorithm = closeAlgorithm;
	controller.abortAlgorithm = abortAlgorithm;
	writableStreamUpdateBackpressure(stream, writableControllerGetBackpressure(controller));
	const startResult = startAlgorithm();
	uponPromise(
		Promise.resolve(startResult),
		() => {
			controller.started = true;
			writableControllerAdvanceQueueIfNeeded(controller);
		},
		(reason) => {
			controller.started = true;
			writableStreamDealWithRejection(stream, reason);
		},
	);
}

function writableControllerAdvanceQueueIfNeeded(controller: WritableControllerInternal): void {
	const stream = controller.stream;
	if (!controller.started) return;
	if (stream.inFlightWriteRequest !== undefined) return;
	const state = stream.state;
	if (state === "erroring") {
		writableStreamFinishErroring(stream);
		return;
	}
	if (controller.queue.length === 0) return;
	const value = controller.queue.peek();
	if (value === CLOSE_SENTINEL) writableControllerProcessClose(controller);
	else writableControllerProcessWrite(controller, value);
}

function writableControllerClearAlgorithms(controller: WritableControllerInternal): void {
	controller.writeAlgorithm = undefined;
	controller.closeAlgorithm = undefined;
	controller.abortAlgorithm = undefined;
	controller.strategySize = undefined;
}

function writableControllerClose(controller: WritableControllerInternal): void {
	controller.queue.enqueue(CLOSE_SENTINEL, 0);
	writableControllerAdvanceQueueIfNeeded(controller);
}

function writableControllerError(controller: WritableControllerInternal, error: unknown): void {
	const stream = controller.stream;
	writableControllerClearAlgorithms(controller);
	writableStreamStartErroring(stream, error);
}

/** `WritableStreamDefaultControllerErrorIfNeeded`. */
export function writableControllerErrorIfNeeded(controller: WritableControllerInternal, error: unknown): void {
	if (controller.stream.state === "writable") writableControllerError(controller, error);
}

function writableControllerGetBackpressure(controller: WritableControllerInternal): boolean {
	return writableControllerGetDesiredSize(controller) <= 0;
}

function writableControllerGetChunkSize(controller: WritableControllerInternal, chunk: unknown): number {
	const size = controller.strategySize;
	if (size === undefined) return 1;
	try {
		return size(chunk);
	} catch (error) {
		writableControllerErrorIfNeeded(controller, error);
		return 1;
	}
}

function writableControllerGetDesiredSize(controller: WritableControllerInternal): number {
	return controller.strategyHWM - controller.queue.total;
}

function writableControllerProcessClose(controller: WritableControllerInternal): void {
	const stream = controller.stream;
	writableStreamMarkCloseRequestInFlight(stream);
	controller.queue.dequeue();
	const close = controller.closeAlgorithm;
	writableControllerClearAlgorithms(controller);
	uponPromise(
		close === undefined ? Promise.resolve(undefined) : close(),
		() => writableStreamFinishInFlightClose(stream),
		(reason) => writableStreamFinishInFlightCloseWithError(stream, reason),
	);
}

function writableControllerProcessWrite(controller: WritableControllerInternal, chunk: unknown): void {
	const stream = controller.stream;
	writableStreamMarkFirstWriteRequestInFlight(stream);
	const write = controller.writeAlgorithm as (chunk: unknown) => Promise<unknown>;
	uponPromise(
		write(chunk),
		() => {
			writableStreamFinishInFlightWrite(stream);
			const state = stream.state;
			controller.queue.dequeue();
			if (!writableStreamCloseQueuedOrInFlight(stream) && state === "writable") {
				writableStreamUpdateBackpressure(stream, writableControllerGetBackpressure(controller));
			}
			writableControllerAdvanceQueueIfNeeded(controller);
		},
		(reason) => {
			if (stream.state === "writable") writableControllerClearAlgorithms(controller);
			writableStreamFinishInFlightWriteWithError(stream, reason);
		},
	);
}

function writableControllerWrite(controller: WritableControllerInternal, chunk: unknown, chunkSize: number): void {
	try {
		controller.queue.enqueue(chunk, chunkSize);
	} catch (error) {
		writableControllerErrorIfNeeded(controller, error);
		return;
	}
	const stream = controller.stream;
	if (!writableStreamCloseQueuedOrInFlight(stream) && stream.state === "writable") {
		writableStreamUpdateBackpressure(stream, writableControllerGetBackpressure(controller));
	}
	writableControllerAdvanceQueueIfNeeded(controller);
}

webidl(WritableStream, "WritableStream", ["locked", "abort", "close", "getWriter"]);
webidl(WritableStreamDefaultWriter, "WritableStreamDefaultWriter", ["closed", "desiredSize", "ready", "abort", "close", "releaseLock", "write"]);
webidl(WritableStreamDefaultController, "WritableStreamDefaultController", ["signal", "error"]);

defineInspect(WritableStream, (self) => {
	const stream = streamOf(self);
	return stream === undefined ? {} : { locked: stream.writer !== undefined, state: stream.state };
});
defineInspect(WritableStreamDefaultWriter, (self) => {
	const writer = writerOf(self);
	return writer === undefined ? {} : { stream: writer.stream?.object, close: writer.closed.promise, ready: writer.ready.promise, desiredSize: writer.stream === undefined ? null : writerGetDesiredSize(writer) };
});
defineInspect(WritableStreamDefaultController, (self) => {
	const controller = controllerOf(self);
	return controller === undefined ? {} : { stream: controller.stream.object };
});
