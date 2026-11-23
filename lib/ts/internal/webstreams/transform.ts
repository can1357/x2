// internal:webstreams/transform — `TransformStream` and `TransformStreamDefaultController`, with
// `createTransformStream` for the runtime's own transforms (text coding, compression).

import {
	type Deferred,
	type Dynamic,
	deferred,
	defineInspect,
	illegalConstructor,
	invalidState,
	invalidThis,
	promiseCall,
	uponPromise,
	webidl,
	wrongReceiver,
} from "internal:webstreams/util";
import {
	type DefaultControllerInternal,
	type ReadableStream,
	type ReadableStreamInternal,
	createReadableStream,
	defaultControllerCanCloseOrEnqueue,
	defaultControllerClose,
	defaultControllerEnqueue,
	defaultControllerError,
	defaultControllerGetDesiredSize,
	defaultControllerHasBackpressure,
} from "internal:webstreams/readable";
import {
	type WritableStream,
	type WritableStreamInternal,
	createWritableStream,
	writableControllerErrorIfNeeded,
} from "internal:webstreams/writable";
import { extractHighWaterMark, extractSizeAlgorithm, type SizeAlgorithm } from "internal:webstreams/strategies";

const CREATE = Symbol("create");

export class TransformStreamInternal {
	readable!: ReadableStreamInternal;
	writable!: WritableStreamInternal;
	backpressure: boolean | undefined = undefined;
	backpressureChangePromise: Deferred<undefined> | undefined = undefined;
	controller!: TransformControllerInternal;
	object: TransformStream | undefined = undefined;
}

export class TransformControllerInternal {
	stream!: TransformStreamInternal;
	transformAlgorithm: ((chunk: unknown) => Promise<unknown>) | undefined = undefined;
	flushAlgorithm: (() => Promise<unknown>) | undefined = undefined;
	cancelAlgorithm: ((reason: unknown) => Promise<unknown>) | undefined = undefined;
	finishPromise: Deferred<undefined> | undefined = undefined;
	object!: TransformStreamDefaultController;
}

let streamOf: (value: unknown) => TransformStreamInternal | undefined;
let controllerOf: (value: unknown) => TransformControllerInternal | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

export class TransformStream {
	#s: TransformStreamInternal;

	static {
		streamOf = (value) => (isObject(value) && #s in value ? value.#s : undefined);
	}

	constructor(transformer: Dynamic = undefined, writableStrategy: Dynamic = undefined, readableStrategy: Dynamic = undefined) {
		if (transformer === CREATE) {
			this.#s = writableStrategy as TransformStreamInternal;
			this.#s.object = this;
			return;
		}
		const source = transformer === undefined ? null : transformer;
		if (source !== null && typeof source !== "object" && typeof source !== "function") {
			throw new TypeError("TransformStream constructor takes an object as its first argument");
		}
		const writableInit = writableStrategy === undefined ? {} : writableStrategy;
		const readableInit = readableStrategy === undefined ? {} : readableStrategy;
		if (writableInit === null || (typeof writableInit !== "object" && typeof writableInit !== "function")) {
			throw new TypeError("TransformStream constructor takes an object as its second argument, if any");
		}
		if (readableInit === null || (typeof readableInit !== "object" && typeof readableInit !== "function")) {
			throw new TypeError("TransformStream constructor takes an object as its third argument, if any");
		}
		const start = source === null ? undefined : source.start;
		const transform = source === null ? undefined : source.transform;
		const flush = source === null ? undefined : source.flush;
		const cancel = source === null ? undefined : source.cancel;
		if (source !== null && source.readableType !== undefined) throw new RangeError("The transformer's 'readableType' property is reserved and must not be present");
		if (source !== null && source.writableType !== undefined) throw new RangeError("The transformer's 'writableType' property is reserved and must not be present");
		if (start !== undefined && typeof start !== "function") throw new TypeError("The transformer's 'start' property must be a function");
		if (transform !== undefined && typeof transform !== "function") throw new TypeError("The transformer's 'transform' property must be a function");
		if (flush !== undefined && typeof flush !== "function") throw new TypeError("The transformer's 'flush' property must be a function");
		if (cancel !== undefined && typeof cancel !== "function") throw new TypeError("The transformer's 'cancel' property must be a function");
		const readableHighWaterMark = extractHighWaterMark(readableInit, 0);
		const readableSize = extractSizeAlgorithm(readableInit);
		const writableHighWaterMark = extractHighWaterMark(writableInit, 1);
		const writableSize = extractSizeAlgorithm(writableInit);
		const stream = new TransformStreamInternal();
		stream.object = this;
		this.#s = stream;
		const startPromise = deferred<undefined>();
		initializeTransformStream(stream, startPromise.promise, writableHighWaterMark, writableSize, readableHighWaterMark, readableSize);
		const controller = new TransformControllerInternal();
		new TransformStreamDefaultController(CREATE, controller);
		const transformAlgorithm =
			transform === undefined
				? (chunk: unknown): Promise<unknown> => {
						try {
							transformControllerEnqueue(controller, chunk);
							return Promise.resolve(undefined);
						} catch (error) {
							return Promise.reject(error);
						}
					}
				: (chunk: unknown): Promise<unknown> => promiseCall(transform, source, chunk, controller.object);
		setUpTransformController(
			stream,
			controller,
			transformAlgorithm,
			() => promiseCall(flush, source, controller.object),
			(reason) => promiseCall(cancel, source, reason),
		);
		try {
			startPromise.resolve(start === undefined ? undefined : start.call(source, controller.object));
		} catch (error) {
			startPromise.reject(error);
			throw error;
		}
	}

	get readable(): ReadableStream {
		const stream = streamOf(this);
		if (stream === undefined) throw invalidThis("TransformStream");
		return stream.readable.object;
	}

	get writable(): WritableStream {
		const stream = streamOf(this);
		if (stream === undefined) throw invalidThis("TransformStream");
		return stream.writable.object;
	}
}

/**
 * A transform stream from algorithms; `transform(chunk, enqueue)` and `flush(enqueue)` may
 * return a promise or throw. Used by `TextEncoderStream`, `TextDecoderStream` and the
 * compression streams, which expose its `readable`/`writable` through their own classes.
 */
export function createTransformStream(
	transform: (chunk: unknown, controller: TransformControllerInternal) => unknown,
	flush: (controller: TransformControllerInternal) => unknown,
	cancel: (reason: unknown) => unknown = () => undefined,
	writableHighWaterMark = 1,
	readableHighWaterMark = 0,
): TransformStreamInternal {
	const stream = new TransformStreamInternal();
	const startPromise = Promise.resolve(undefined);
	initializeTransformStream(stream, startPromise, writableHighWaterMark, undefined, readableHighWaterMark, undefined);
	const controller = new TransformControllerInternal();
	new TransformStreamDefaultController(CREATE, controller);
	const wrap = (run: () => unknown): Promise<unknown> => {
		try {
			return Promise.resolve(run());
		} catch (error) {
			return Promise.reject(error);
		}
	};
	setUpTransformController(
		stream,
		controller,
		(chunk) => wrap(() => transform(chunk, controller)),
		() => wrap(() => flush(controller)),
		(reason) => wrap(() => cancel(reason)),
	);
	return stream;
}

function initializeTransformStream(
	stream: TransformStreamInternal,
	startPromise: Promise<undefined>,
	writableHighWaterMark: number,
	writableSizeAlgorithm: SizeAlgorithm | undefined,
	readableHighWaterMark: number,
	readableSizeAlgorithm: SizeAlgorithm | undefined,
): void {
	stream.writable = createWritableStream(
		() => startPromise,
		(chunk) => transformStreamDefaultSinkWriteAlgorithm(stream, chunk),
		() => transformStreamDefaultSinkCloseAlgorithm(stream),
		(reason) => transformStreamDefaultSinkAbortAlgorithm(stream, reason),
		writableHighWaterMark,
		writableSizeAlgorithm,
	);
	stream.readable = createReadableStream(
		() => startPromise,
		() => transformStreamDefaultSourcePullAlgorithm(stream),
		(reason) => transformStreamDefaultSourceCancelAlgorithm(stream, reason),
		readableHighWaterMark,
		readableSizeAlgorithm,
	);
	stream.backpressure = undefined;
	stream.backpressureChangePromise = undefined;
	transformStreamSetBackpressure(stream, true);
}

function readableController(stream: TransformStreamInternal): DefaultControllerInternal {
	return stream.readable.controller as DefaultControllerInternal;
}

function transformStreamError(stream: TransformStreamInternal, error: unknown): void {
	defaultControllerError(readableController(stream), error);
	transformStreamErrorWritableAndUnblockWrite(stream, error);
}

function transformStreamErrorWritableAndUnblockWrite(stream: TransformStreamInternal, error: unknown): void {
	transformControllerClearAlgorithms(stream.controller);
	writableControllerErrorIfNeeded(stream.writable.controller, error);
	transformStreamUnblockWrite(stream);
}

function transformStreamUnblockWrite(stream: TransformStreamInternal): void {
	if (stream.backpressure) transformStreamSetBackpressure(stream, false);
}

function transformStreamSetBackpressure(stream: TransformStreamInternal, backpressure: boolean): void {
	if (stream.backpressureChangePromise !== undefined) stream.backpressureChangePromise.resolve(undefined);
	stream.backpressureChangePromise = deferred();
	stream.backpressure = backpressure;
}

// ---------------------------------------------------------------------------------------
// TransformStreamDefaultController.
// ---------------------------------------------------------------------------------------

export class TransformStreamDefaultController {
	#c: TransformControllerInternal;

	static {
		controllerOf = (value) => (isObject(value) && #c in value ? value.#c : undefined);
	}

	constructor(token: unknown = undefined) {
		if (token !== CREATE) throw illegalConstructor();
		this.#c = arguments[1] as TransformControllerInternal;
		this.#c.object = this;
	}

	get desiredSize(): number | null {
		const controller = controllerOf(this);
		if (controller === undefined) throw invalidThis("TransformStreamDefaultController");
		return defaultControllerGetDesiredSize(readableController(controller.stream));
	}

	enqueue(chunk: unknown = undefined): void {
		const controller = controllerOf(this);
		if (controller === undefined) throw wrongReceiver("TransformStreamDefaultController", "enqueue");
		transformControllerEnqueue(controller, chunk);
	}

	error(reason: unknown = undefined): void {
		const controller = controllerOf(this);
		if (controller === undefined) throw wrongReceiver("TransformStreamDefaultController", "error");
		transformStreamError(controller.stream, reason);
	}

	terminate(): void {
		const controller = controllerOf(this);
		if (controller === undefined) throw wrongReceiver("TransformStreamDefaultController", "terminate");
		transformControllerTerminate(controller);
	}
}

function setUpTransformController(
	stream: TransformStreamInternal,
	controller: TransformControllerInternal,
	transformAlgorithm: (chunk: unknown) => Promise<unknown>,
	flushAlgorithm: () => Promise<unknown>,
	cancelAlgorithm: (reason: unknown) => Promise<unknown>,
): void {
	controller.stream = stream;
	stream.controller = controller;
	controller.transformAlgorithm = transformAlgorithm;
	controller.flushAlgorithm = flushAlgorithm;
	controller.cancelAlgorithm = cancelAlgorithm;
}

function transformControllerClearAlgorithms(controller: TransformControllerInternal): void {
	controller.transformAlgorithm = undefined;
	controller.flushAlgorithm = undefined;
	controller.cancelAlgorithm = undefined;
}

/** `TransformStreamDefaultControllerEnqueue`. */
export function transformControllerEnqueue(controller: TransformControllerInternal, chunk: unknown): void {
	const stream = controller.stream;
	const readable = readableController(stream);
	if (!defaultControllerCanCloseOrEnqueue(readable)) throw invalidState("Controller is already closed");
	try {
		defaultControllerEnqueue(readable, chunk);
	} catch (error) {
		transformStreamErrorWritableAndUnblockWrite(stream, error);
		throw stream.readable.storedError;
	}
	const backpressure = defaultControllerHasBackpressure(readable);
	if (backpressure !== stream.backpressure) transformStreamSetBackpressure(stream, true);
}

/** `TransformStreamDefaultControllerError`. */
export function transformControllerError(controller: TransformControllerInternal, error: unknown): void {
	transformStreamError(controller.stream, error);
}

function transformControllerPerformTransform(controller: TransformControllerInternal, chunk: unknown): Promise<undefined> {
	const transform = controller.transformAlgorithm as (chunk: unknown) => Promise<unknown>;
	return transform(chunk).then(
		() => undefined,
		(reason) => {
			transformStreamError(controller.stream, reason);
			throw reason;
		},
	);
}

/** `TransformStreamDefaultControllerTerminate`. */
export function transformControllerTerminate(controller: TransformControllerInternal): void {
	const stream = controller.stream;
	defaultControllerClose(readableController(stream));
	transformStreamErrorWritableAndUnblockWrite(stream, new TypeError("The TransformStream has been terminated"));
}

// ---------------------------------------------------------------------------------------
// Sink and source algorithms.
// ---------------------------------------------------------------------------------------

function transformStreamDefaultSinkWriteAlgorithm(stream: TransformStreamInternal, chunk: unknown): Promise<undefined> {
	const controller = stream.controller;
	if (stream.backpressure) {
		const change = (stream.backpressureChangePromise as Deferred<undefined>).promise;
		return change.then(() => {
			const writable = stream.writable;
			if (writable.state === "erroring") throw writable.storedError;
			return transformControllerPerformTransform(controller, chunk);
		});
	}
	return transformControllerPerformTransform(controller, chunk);
}

function transformStreamDefaultSinkAbortAlgorithm(stream: TransformStreamInternal, reason: unknown): Promise<undefined> {
	const controller = stream.controller;
	if (controller.finishPromise !== undefined) return controller.finishPromise.promise;
	const readable = stream.readable;
	const finish = deferred<undefined>();
	controller.finishPromise = finish;
	const cancel = controller.cancelAlgorithm;
	transformControllerClearAlgorithms(controller);
	uponPromise(
		cancel === undefined ? Promise.resolve(undefined) : cancel(reason),
		() => {
			if (readable.state === "errored") {
				finish.reject(readable.storedError);
			} else {
				defaultControllerError(readable.controller as DefaultControllerInternal, reason);
				finish.resolve(undefined);
			}
		},
		(error) => {
			defaultControllerError(readable.controller as DefaultControllerInternal, error);
			finish.reject(error);
		},
	);
	return finish.promise;
}

function transformStreamDefaultSinkCloseAlgorithm(stream: TransformStreamInternal): Promise<undefined> {
	const controller = stream.controller;
	if (controller.finishPromise !== undefined) return controller.finishPromise.promise;
	const readable = stream.readable;
	const finish = deferred<undefined>();
	controller.finishPromise = finish;
	const flush = controller.flushAlgorithm;
	transformControllerClearAlgorithms(controller);
	uponPromise(
		flush === undefined ? Promise.resolve(undefined) : flush(),
		() => {
			if (readable.state === "errored") {
				finish.reject(readable.storedError);
			} else {
				const readableCtl = readable.controller as DefaultControllerInternal;
				if (defaultControllerCanCloseOrEnqueue(readableCtl)) defaultControllerClose(readableCtl);
				finish.resolve(undefined);
			}
		},
		(error) => {
			defaultControllerError(readable.controller as DefaultControllerInternal, error);
			finish.reject(error);
		},
	);
	return finish.promise;
}

function transformStreamDefaultSourcePullAlgorithm(stream: TransformStreamInternal): Promise<undefined> {
	transformStreamSetBackpressure(stream, false);
	return (stream.backpressureChangePromise as Deferred<undefined>).promise;
}

function transformStreamDefaultSourceCancelAlgorithm(stream: TransformStreamInternal, reason: unknown): Promise<undefined> {
	const controller = stream.controller;
	if (controller.finishPromise !== undefined) return controller.finishPromise.promise;
	const writable = stream.writable;
	const finish = deferred<undefined>();
	controller.finishPromise = finish;
	const cancel = controller.cancelAlgorithm;
	transformControllerClearAlgorithms(controller);
	uponPromise(
		cancel === undefined ? Promise.resolve(undefined) : cancel(reason),
		() => {
			if (writable.state === "errored") {
				finish.reject(writable.storedError);
			} else {
				writableControllerErrorIfNeeded(writable.controller, reason);
				transformStreamUnblockWrite(stream);
				finish.resolve(undefined);
			}
		},
		(error) => {
			writableControllerErrorIfNeeded(writable.controller, error);
			transformStreamUnblockWrite(stream);
			finish.reject(error);
		},
	);
	return finish.promise;
}

webidl(TransformStream, "TransformStream", ["readable", "writable"]);
webidl(TransformStreamDefaultController, "TransformStreamDefaultController", ["desiredSize", "enqueue", "error", "terminate"]);

defineInspect(TransformStream, (self) => {
	const stream = streamOf(self);
	return stream === undefined ? {} : { readable: stream.readable.object, writable: stream.writable.object, backpressure: stream.backpressure };
});
defineInspect(TransformStreamDefaultController, (self) => {
	const controller = controllerOf(self);
	return controller === undefined ? {} : { stream: controller.stream.object };
});
