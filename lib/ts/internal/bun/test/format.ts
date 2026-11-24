// internal:bun/test/format — Bun's `JestPrettyFormat` (what `bun:test` diffs and snapshots
// print), over the value classification `internal:bun/inspect` shares with the console
// formatter.
//
// Ported from Bun src/runtime/test_runner/pretty_format.rs.

import { prettyFmt } from "internal:bun/pretty-fmt";
import { isMockFunction } from "internal:bun/test/mock";
import { isProxy } from "internal:types";
import { formatForeignPython, isForeignPython } from "internal:util/inspect";
import {
    byteView,
    type Cell,
    formatDouble,
    getClassName,
    getNameProperty,
    GETTER_SETTER,
    GetterSetter,
    instanceOfGlobal,
    isAsciiIdentifier,
    isAsymmetricMatcher,
    isBooleanObject,
    isBunPrivate,
    isClass,
    isDate,
    isDomWrapper,
    isErrorInstance,
    isEvent,
    isInt32,
    isJsonCell,
    isLatin1,
    isMap,
    isNumberObject,
    isPromise,
    isRegExp,
    isSet,
    isStringLike,
    isStringObject,
    isWeakMap,
    isWeakSet,
    jsonQuoteLatin1,
    jsonStringify,
    type MatcherPrinter,
    orderedProperties,
    printAsymmetricMatcher,
    propertyValue,
    REACT_ELEMENT,
    REACT_FRAGMENT,
    type Tag,
    toInt32,
    toWellFormed,
    typedArrayName,
    typedElement,
    writeBlob,
    writeRequest,
    writeResponse,
    writeTimer,
} from "internal:bun/inspect";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

// ───────────────────────────── JestPrettyFormat ─────────────────────────────



interface TagResult {
    tag: Tag;
    cell: Cell;
}



/** Bun `JestPrettyFormat` `Tag::get`. */
function prettyTag(value: unknown): TagResult {
    if (value === undefined) return { tag: "Undefined", cell: "None" };
    if (value === null) return { tag: "Null", cell: "None" };
    if (value === GETTER_SETTER) return { tag: "NativeCode", cell: "GetterSetter" };
    switch (typeof value) {
        case "number":
            return { tag: isInt32(value) ? "Integer" : "Double", cell: "None" };
        case "boolean":
            return { tag: "Boolean", cell: "None" };
        case "string":
            return { tag: "String", cell: "String" };
        case "symbol":
            return { tag: "Symbol", cell: "Symbol" };
        case "bigint":
            return { tag: "BigInt", cell: "BigInt" };
    }
    const obj = value as Dynamic;
    if (isAsymmetricMatcher(obj) || isBunPrivate(obj)) return { tag: "Private", cell: "DOMWrapper" };
    // A mock function is a constructible native function to JSC: a class named `Function`.
    if (isMockFunction(obj)) return { tag: "Class", cell: "Mock" };
    if (typeof obj === "function") {
        if (isClass(obj)) return { tag: "Class", cell: "Function" };
        return { tag: "Function", cell: "Function" };
    }
    if (isProxy(obj)) return { tag: "JSON", cell: "Proxy" };
    if (isDomWrapper(obj)) return { tag: "Private", cell: "DOMWrapper" };
    if (isReactElement(obj)) return { tag: "JSX", cell: "Object" };
    if (isErrorInstance(obj)) return { tag: "Error", cell: "Object" };
    if (Array.isArray(obj)) return { tag: "Array", cell: "Array" };
    if (isNumberObject(obj)) return { tag: "Double", cell: "Object" };
    if (isStringObject(obj)) return { tag: "String", cell: "StringObject" };
    if (isBooleanObject(obj)) return { tag: "Boolean", cell: "Object" };
    if (isRegExp(obj)) return { tag: "String", cell: "RegExp" };
    if (isMap(obj)) return { tag: "Map", cell: "Map" };
    if (isWeakMap(obj)) return { tag: "Map", cell: "WeakMap" };
    if (isSet(obj)) return { tag: "Set", cell: "Set" };
    if (isWeakSet(obj)) return { tag: "Set", cell: "WeakSet" };
    if (isDate(obj)) return { tag: "JSON", cell: "Date" };
    if (isPromise(obj)) return { tag: "Promise", cell: "Object" };
    const typed = typedArrayName(obj);
    if (typed !== undefined) return { tag: "TypedArray", cell: typed === "Uint8Array" ? "Uint8Array" : "TypedArray" };
    if (isEvent(obj)) return { tag: "Event", cell: "Event" };
    if (isJsonCell(obj)) return { tag: "JSON", cell: "Object" };
    if (isForeignPython(obj)) return { tag: "Python", cell: "Object" };
    return { tag: "Object", cell: "Object" };
}

function isReactElement(obj: Dynamic): boolean {
    let desc: PropertyDescriptor | undefined;
    try {
        desc = Object.getOwnPropertyDescriptor(obj, "$$typeof");
    } catch {
        return false;
    }
    if (desc === undefined) return false;
    const typeofSymbol = "value" in desc ? desc.value : desc.get?.call(obj);
    return typeofSymbol === REACT_ELEMENT || typeofSymbol === REACT_FRAGMENT;
}


/** Options of `prettyFormat`. */
export interface PrettyFormatOptions {
    /** ANSI colours (`FormatOptions.enable_colors`). */
    colors?: boolean;
    /** Print strings quoted (`FormatOptions.quote_strings`); nested strings are always quoted. */
    quoteStrings?: boolean;
}

class PrettyFormatter implements MatcherPrinter {
    out = "";
    indent = 0;
    quoteStrings = false;
    estimatedLineLength = 0;
    alwaysNewlineScope = false;
    readonly colors: boolean;
    private readonly visited: unknown[] = [];

    constructor(colors: boolean) {
        this.colors = colors;
    }

    private c(template: string): string {
        return prettyFmt(template, this.colors);
    }

    goodTimeForANewLine(): boolean {
        if (this.estimatedLineLength > 80) {
            this.resetLine();
            return true;
        }
        return false;
    }

    resetLine(): void {
        this.estimatedLineLength = this.indent * 2;
    }

    addForNewLine(len: number): void {
        this.estimatedLineLength += len;
    }

    writeIndent(): void {
        this.out += "  ".repeat(Math.min(this.indent, 32));
    }

    printComma(): void {
        this.out += this.c("<r><d>,<r>");
        this.estimatedLineLength += 1;
    }

    format(result: TagResult, value: unknown): void {
        this.printAs(result.tag, value, result.cell);
    }

    printAs(tag: Tag, value: unknown, cell: Cell): void {
        const circular = tag === "Array" || tag === "Object" || tag === "Map" || tag === "Set" || tag === "JSX";
        if (circular) {
            if (this.visited.includes(value)) {
                this.out += this.c("<r><cyan>[Circular]<r>");
                return;
            }
            this.visited.push(value);
        }
        try {
            this.printTag(tag, value, cell);
        } finally {
            if (circular) {
                const at = this.visited.lastIndexOf(value);
                if (at >= 0) this.visited.splice(at, 1);
            }
        }
    }

    private printTag(tag: Tag, value: Dynamic, cell: Cell): void {
        switch (tag) {
            case "String":
                return this.printString(value, cell);
            case "Integer": {
                const text = String(value);
                this.addForNewLine(text.length);
                this.out += this.c("<r><yellow>") + text + this.c("<r>");
                return;
            }
            case "BigInt": {
                const text = String(value);
                this.addForNewLine(text.length);
                this.out += `${this.c("<r><yellow>")}${text}n${this.c("<r>")}`;
                return;
            }
            case "Double": {
                if (typeof value === "object") return this.printAs("Object", value, "Object");
                let text: string;
                if (value === Infinity) text = "Infinity";
                else if (value === -Infinity) text = "-Infinity";
                else if (Number.isNaN(value)) text = "NaN";
                else text = formatDouble(value);
                this.addForNewLine(text.length);
                this.out += this.c("<r><yellow>") + text + this.c("<r>");
                return;
            }
            case "Undefined":
                this.addForNewLine(9);
                this.out += `${this.c("<r><d>")}undefined${this.c("<r>")}`;
                return;
            case "Null":
                this.addForNewLine(4);
                this.out += `${this.c("<r><yellow>")}null${this.c("<r>")}`;
                return;
            case "Symbol": {
                const description = (value as symbol).description ?? "";
                this.addForNewLine("Symbol".length);
                if (description !== "") {
                    this.addForNewLine(description.length + 2);
                    this.out += `${this.c("<r><blue>")}Symbol(${description})${this.c("<r>")}`;
                } else {
                    this.out += `${this.c("<r><blue>")}Symbol${this.c("<r>")}`;
                }
                return;
            }
            case "Error": {
                const className = getClassName(value);
                const message = value.message;
                const text = message === undefined || message === null ? "" : String(message);
                this.out += text === "" ? `[${className}]` : `[${className}: ${text}]`;
                return;
            }
            case "Class": {
                const printable = cell === "Mock" ? "Function" : isProxy(value) ? "ProxyObject" : getClassName(value);
                this.addForNewLine(printable.length);
                this.out +=
                    printable === ""
                        ? `${this.c("<cyan>")}[class]${this.c("<r>")}`
                        : `${this.c("<cyan>")}[class ${printable}]${this.c("<r>")}`;
                return;
            }
            case "Function": {
                const printable = isProxy(value) ? "" : getNameProperty(value);
                this.out +=
                    printable === ""
                        ? `${this.c("<cyan>")}[Function]${this.c("<r>")}`
                        : `${this.c("<cyan>")}[Function: ${printable}]${this.c("<r>")}`;
                return;
            }
            case "Array":
                return this.printArray(value);
            case "Private":
                return this.printPrivate(value, cell);
            case "NativeCode":
                this.addForNewLine("[native code]".length);
                this.out += "[native code]";
                return;
            case "Promise":
                if (this.goodTimeForANewLine()) {
                    this.out += "\n";
                    this.writeIndent();
                }
                this.out += "Promise {}";
                return;
            case "Boolean":
                if (typeof value === "object") return this.printAs("Object", value, "Object");
                if (value) {
                    this.addForNewLine(4);
                    this.out += this.c("<r><yellow>true<r>");
                } else {
                    this.addForNewLine(5);
                    this.out += this.c("<r><yellow>false<r>");
                }
                return;
            case "GlobalObject":
                this.addForNewLine("[this.globalThis]".length);
                this.out += this.c("<cyan>[this.globalThis]<r>");
                return;
            case "Map":
                return this.printMap(value, cell);
            case "Set":
                return this.printSet(value, cell);
            case "JSON":
                return this.printJson(value, cell);
            case "Event":
                return this.printEvent(value);
            case "JSX":
                return this.printJsx(value);
            case "Object":
                return this.printObject(value);
            case "TypedArray":
                return this.printTypedArray(value, cell);
            case "Python": {
                const text = formatForeignPython(value);
                this.addForNewLine(text.length);
                const indented = text.replaceAll("\n", `\n${"  ".repeat(this.indent)}`);
                this.out += this.c("<r><cyan>") + indented + this.c("<r>");
                return;
            }
        }
    }

    private printString(value: Dynamic, cell: Cell): void {
        if (cell === "StringObject") {
            const str: string = value.valueOf();
            this.addForNewLine(str.length);
            if (str.length === 0) {
                this.out += "String {}";
                return;
            }
            if (this.indent === 0) this.out += "\n";
            this.out += "String {\n";
            this.indent += 1;
            this.resetLine();
            this.writeIndent();
            for (let i = 0; i < str.length; i++) {
                this.out += `"${i}": "${toWellFormed(str[i])}",\n`;
                if (i !== str.length - 1) this.writeIndent();
            }
            this.resetLine();
            this.out += "}\n";
            this.indent = Math.max(0, this.indent - 1);
            return;
        }
        const str = cell === "RegExp" ? String(value) : typeof value === "string" ? value : String(value);
        this.addForNewLine(str.length);
        if (this.quoteStrings && cell !== "RegExp") {
            if (str.length === 0) {
                this.out += '""';
                return;
            }
            if (this.colors) this.out += this.c("<r><green>");
            const hasNewline = /[\n\r]/.test(str);
            if (hasNewline) this.out += "\n";
            this.out += '"';
            let remaining = str;
            for (;;) {
                const at = remaining.search(/[\\\r]/);
                if (at < 0) break;
                if (remaining[at] === "\\") {
                    this.out += `${remaining.slice(0, at)}\\`;
                } else if (at + 1 < remaining.length && remaining[at + 1] === "\n") {
                    this.out += remaining.slice(0, at);
                } else {
                    this.out += `${remaining.slice(0, at)}\n`;
                }
                remaining = remaining.slice(at + 1);
            }
            this.out += `${remaining}"`;
            if (hasNewline) this.out += "\n";
            if (this.colors) this.out += this.c("<r>");
            return;
        }
        if (cell === "RegExp" && this.colors) this.out += this.c("<r><red>");
        this.out += toWellFormed(str);
        if (cell === "RegExp" && this.colors) this.out += this.c("<r>");
    }

    private printArray(value: Dynamic): void {
        const len = toUint32(value.length);
        if (len === 0) {
            this.out += "[]";
            this.addForNewLine(2);
            return;
        }
        if (this.indent === 0) this.out += "\n";
        let wasGoodTime = this.alwaysNewlineScope;
        this.indent += 1;
        this.addForNewLine(2);
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            {
                const element = value[0];
                const tag = prettyTag(element);
                wasGoodTime = wasGoodTime || !isPrimitiveTag(tag.tag) || this.goodTimeForANewLine();
                this.resetLine();
                this.out += "[\n";
                this.writeIndent();
                this.addForNewLine(1);
                this.format(tag, element);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                if (len === 1) this.printComma();
            }
            for (let i = 1; i < len; i++) {
                this.printComma();
                this.out += "\n";
                this.writeIndent();
                const element = value[i];
                const tag = prettyTag(element);
                this.format(tag, element);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                if (i === len - 1) this.printComma();
            }
        } finally {
            this.quoteStrings = prevQuoteStrings;
            this.indent = Math.max(0, this.indent - 1);
        }
        void wasGoodTime;
        this.resetLine();
        this.out += "\n";
        this.writeIndent();
        this.out += "]";
        if (this.indent === 0) this.out += "\n";
        this.resetLine();
        this.addForNewLine(1);
    }

    private printPrivate(value: Dynamic, cell: Cell): void {
        if (writeTimer(this, value)) return;
        if (instanceOfGlobal(value, "Response")) {
            // Bun's arm for `Response` does not return after the response printer: the object
            // printer follows it (`Response {}`).
            writeResponse(this, value);
            this.printAs("Object", value, "DOMWrapper");
            return;
        }
        if (instanceOfGlobal(value, "Request")) {
            writeRequest(this, value);
            return;
        }
        if (instanceOfGlobal(value, "Blob")) {
            writeBlob(this, value);
            return;
        }
        if (instanceOfGlobal(value, "FormData")) {
            const toJSON = value.toJSON;
            if (typeof toJSON === "function") {
                this.addForNewLine("FormData (entries) ".length);
                this.out += this.c("<r><blue>FormData<r> <d>(entries)<r> ");
                this.printAs("Object", toJSON.call(value), "Object");
                return;
            }
            this.printAs("Object", value, "Event");
            return;
        }
        if (printAsymmetricMatcher(this, value)) return;
        if (cell !== "DOMWrapper") {
            if (typeof value === "function") return this.printAs("Function", value, cell);
            return this.printAs("Object", value, cell);
        }
        this.printAs("Object", value, "Event");
    }

    private printMap(value: Dynamic, cell: Cell): void {
        const size = cell === "WeakMap" ? undefined : value.size;
        const length = typeof size === "number" ? toInt32(size) : 0;
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        const name = cell === "WeakMap" ? "WeakMap" : "Map";
        if (length === 0) {
            this.quoteStrings = prevQuoteStrings;
            this.out += `${name} {}`;
            return;
        }
        this.out += `\n${name} {\n`;
        this.indent += 1;
        try {
            for (const [key, entry] of value.entries()) {
                this.writeIndent();
                this.format(prettyTag(key), key);
                this.out += " => ";
                this.format(prettyTag(entry), entry);
                this.printComma();
                this.out += "\n";
            }
        } finally {
            this.indent = Math.max(0, this.indent - 1);
            this.quoteStrings = prevQuoteStrings;
        }
        this.writeIndent();
        this.out += "}\n";
    }

    private printSet(value: Dynamic, cell: Cell): void {
        const size = cell === "WeakSet" ? undefined : value.size;
        const length = typeof size === "number" ? toInt32(size) : 0;
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        this.writeIndent();
        const name = cell === "WeakSet" ? "WeakSet" : "Set";
        if (length === 0) {
            this.quoteStrings = prevQuoteStrings;
            this.out += `${name} {}`;
            return;
        }
        this.out += `\n${name} {\n`;
        this.indent += 1;
        try {
            for (const entry of value.values()) {
                this.writeIndent();
                this.format(prettyTag(entry), entry);
                this.printComma();
                this.out += "\n";
            }
        } finally {
            this.indent = Math.max(0, this.indent - 1);
            this.quoteStrings = prevQuoteStrings;
        }
        this.writeIndent();
        this.out += "}\n";
    }

    private printJson(value: Dynamic, cell: Cell): void {
        const str = jsonStringify(value, this.indent);
        this.addForNewLine(str.length);
        if (cell === "Date") {
            // Bun copies the JSON text into a 36-byte buffer and trims the quotes.
            let out = str.length <= 36 ? str : "";
            if (out.length > 2) out = out.slice(1, -1);
            this.out += this.c("<r><magenta>") + out + this.c("<r>");
            return;
        }
        this.out += str;
    }

    private printEvent(value: Dynamic): void {
        const typeValue = value.type;
        const type = typeof typeValue === "string" ? typeValue : undefined;
        if (type !== "message" && type !== "error") {
            this.printAs("Object", value, "Event");
            return;
        }
        const name = type === "message" ? "MessageEvent" : "ErrorEvent";
        this.out += `${this.c("<r><cyan>")}${name}${this.c("<r>")} {\n`;
        this.indent += 1;
        const oldQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        try {
            this.writeIndent();
            this.out += `${this.c("<r>")}type: ${this.c("<green>")}"${type}"${this.c("<r>")}${this.c("<d>")},${this.c("<r>")}\n`;
            const message = value.message;
            if (typeof message === "string") {
                this.writeIndent();
                this.out += `${this.c("<r><blue>")}message${this.c("<d>")}:${this.c("<r>")} `;
                this.format(prettyTag(message), message);
                this.out += ", \n";
            }
            if (type === "message") {
                this.writeIndent();
                this.out += `${this.c("<r><blue>")}data${this.c("<d>")}:${this.c("<r>")} `;
                const data = value.data;
                this.format(prettyTag(data), data);
                this.out += ", \n";
            } else {
                const error = value.error;
                if (error !== undefined) {
                    this.writeIndent();
                    this.out += `${this.c("<r><blue>")}error${this.c("<d>")}:${this.c("<r>")} `;
                    this.format(prettyTag(error), error);
                    this.out += "\n";
                }
            }
        } finally {
            this.quoteStrings = oldQuoteStrings;
            this.indent = Math.max(0, this.indent - 1);
        }
        this.writeIndent();
        this.out += "}";
    }

    private printJsx(value: Dynamic): void {
        this.out += this.c("<r>");
        this.out += "<";
        let needsSpace: boolean;
        let tagName: string;
        let isTagKindPrimitive = false;
        const typeValue = value.type;
        if (typeValue !== undefined) {
            if (typeof typeValue === "symbol") {
                tagName = "";
            } else if (typeof typeValue === "string" || (typeof typeValue === "object" && typeValue !== null && isStringObject(typeValue))) {
                tagName = String(typeValue);
                isTagKindPrimitive = true;
            } else if ((typeof typeValue === "object" && typeValue !== null) || typeof typeValue === "function") {
                const name = getNameProperty(typeValue);
                tagName = name === "" ? "NoName" : name;
            } else {
                tagName = String(typeValue);
            }
            needsSpace = true;
        } else {
            tagName = "unknown";
            needsSpace = true;
        }
        this.out += this.c(isTagKindPrimitive ? "<green>" : "<cyan>");
        this.out += tagName;
        if (this.colors) this.out += this.c("<r>");

        const keyValue = value.key;
        if (keyValue !== undefined && keyValue !== null) {
            this.out += needsSpace ? " key=" : "key=";
            const old = this.quoteStrings;
            this.quoteStrings = true;
            try {
                this.format(prettyTag(keyValue), keyValue);
            } finally {
                this.quoteStrings = old;
            }
            needsSpace = true;
        }

        const props = value.props;
        if (props !== undefined) {
            const prevQuoteStrings = this.quoteStrings;
            this.quoteStrings = true;
            let closed = false;
            try {
                closed = this.printJsxProps(props, tagName, isTagKindPrimitive, needsSpace);
            } finally {
                this.quoteStrings = prevQuoteStrings;
            }
            if (closed) return;
        }
        this.out += " />";
    }

    /** The props and children of a JSX element; true when it printed the closing tag. */
    private printJsxProps(props: Dynamic, tagName: string, isTagKindPrimitive: boolean, needsSpaceIn: boolean): boolean {
        if (props === null || (typeof props !== "object" && typeof props !== "function")) return false;
        let needsSpace = needsSpaceIn;
        // `JSPropertyIterator` with `skip_empty_name`: own enumerable string keys in order.
        const keys = Object.keys(props).filter((key) => key !== "");
        const hasChildren = "children" in props;
        const children = hasChildren ? props.children : undefined;
        if (keys.length === 0) return false;
        this.indent += 1;
        try {
            const countWithoutChildren = keys.length - (hasChildren ? 1 : 0);
            let iterI = 0;
            for (const prop of keys) {
                iterI += 1;
                if (prop === "children") continue;
                const propertyValue = props[prop];
                const tag = prettyTag(propertyValue);
                if (needsSpace) this.out += " ";
                needsSpace = false;
                this.out += `${this.c("<r><blue>")}${prop.slice(0, 128)}${this.c("<d>")}=${this.c("<r>")}`;
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r><green>");
                this.format(tag, propertyValue);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                if (iterI + 1 < countWithoutChildren && iterI > 3) {
                    this.out += "\n";
                    this.writeIndent();
                } else if (iterI + 1 < countWithoutChildren) {
                    this.out += " ";
                }
            }
        } finally {
            this.indent = Math.max(0, this.indent - 1);
        }
        if (!hasChildren) return false;
        const tag = prettyTag(children);
        if (tag.tag !== "String" && tag.tag !== "JSX" && tag.tag !== "Array") return false;
        printChildren: {
            if (tag.tag === "String") {
                const text = String(children);
                if (text.length === 0) break printChildren;
                if (this.colors) this.out += this.c("<r>");
                this.out += ">";
                if (text.length < 128) {
                    this.out += text;
                } else {
                    this.indent += 1;
                    this.out += "\n";
                    this.writeIndent();
                    this.indent = Math.max(0, this.indent - 1);
                    this.out += `${text}\n`;
                    this.writeIndent();
                }
            } else if (tag.tag === "JSX") {
                this.out += ">\n";
                this.indent += 1;
                try {
                    this.writeIndent();
                    this.format(prettyTag(children), children);
                } finally {
                    this.indent = Math.max(0, this.indent - 1);
                }
                this.out += "\n";
                this.writeIndent();
            } else {
                const length = toUint32(children.length);
                if (length === 0) break printChildren;
                this.out += ">\n";
                this.indent += 1;
                this.writeIndent();
                const prev = this.quoteStrings;
                this.quoteStrings = false;
                try {
                    for (let j = 0; j < length; j++) {
                        const child = children[j];
                        this.format(prettyTag(child), child);
                        if (j + 1 < length) {
                            this.out += "\n";
                            this.writeIndent();
                        }
                    }
                } finally {
                    this.quoteStrings = prev;
                    this.indent = Math.max(0, this.indent - 1);
                }
                this.out += "\n";
                this.writeIndent();
            }
            this.out += "</";
            this.out += this.c(isTagKindPrimitive ? "<r><green>" : "<r><cyan>");
            this.out += tagName;
            if (this.colors) this.out += this.c("<r>");
            this.out += ">";
        }
        return true;
    }

    private printObject(value: Dynamic): void {
        const prevQuoteStrings = this.quoteStrings;
        this.quoteStrings = true;
        const prevAlwaysNewlineScope = this.alwaysNewlineScope;
        let alwaysNewline = this.alwaysNewlineScope || this.goodTimeForANewLine();
        let i = 0;
        try {
            for (const prop of orderedProperties(value)) {
                const propValue = prop.accessor ? GETTER_SETTER : prop.value;
                const tag = prettyTag(propValue);
                if (i === 0) {
                    this.handleFirstProperty(value);
                    alwaysNewline = true;
                } else {
                    this.printComma();
                }
                if (i > 0) {
                    if (alwaysNewline || this.alwaysNewlineScope || this.goodTimeForANewLine()) {
                        this.out += "\n";
                        this.writeIndent();
                        this.resetLine();
                    } else {
                        this.estimatedLineLength += 1;
                        this.out += " ";
                    }
                }
                if (typeof prop.key !== "symbol") {
                    const key = prop.key;
                    if (isLatin1(key) && isAsciiIdentifier(key)) {
                        this.addForNewLine(key.length + 2);
                        this.out += `${this.c("<r>")}"${key}"${this.c("<d>")}:${this.c("<r>")} `;
                    } else if (!isLatin1(key)) {
                        this.addForNewLine(key.length + 2);
                        if (this.colors) this.out += this.c("<r><green>");
                        this.out += `"${toWellFormed(key)}"${this.c("<r><d>")}:${this.c("<r>")} `;
                    } else {
                        this.addForNewLine(key.length + 2);
                        this.out += `${this.c("<r><green>")}${jsonQuoteLatin1(key)}${this.c("<r><d>")}:${this.c("<r>")} `;
                    }
                } else {
                    this.addForNewLine(1 + "[Symbol()]:".length + prop.name.length);
                    this.out += `${this.c("<r><d>")}[${this.c("<r><blue>")}Symbol(${prop.name})${this.c("<r><d>")}]:${this.c("<r>")} `;
                }
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r><green>");
                this.format(tag, propValue);
                if (isStringLike(tag.cell) && this.colors) this.out += this.c("<r>");
                i += 1;
            }
        } finally {
            this.alwaysNewlineScope = prevAlwaysNewlineScope;
            this.quoteStrings = prevQuoteStrings;
        }
        if (i === 0) {
            const name = getClassName(value);
            this.out += name !== "Object" ? `${name} {}` : "{}";
            return;
        }
        this.printComma();
        if (alwaysNewline) {
            this.indent = Math.max(0, this.indent - 1);
            this.out += "\n";
            this.writeIndent();
            this.out += "}";
            this.estimatedLineLength += 1;
        } else {
            this.estimatedLineLength += 2;
            this.out += " }";
        }
        if (this.indent === 0) this.out += "\n";
    }

    /** Bun `PropertyIterator::handle_first_property`. */
    private handleFirstProperty(value: Dynamic): void {
        if (typeof value !== "function") {
            let name = getNameProperty(value);
            if (name !== "" && name !== "Object") {
                this.out += `${name} `;
            } else {
                name = getNameProperty(Object.getPrototypeOf(value));
                if (name !== "" && name !== "Object") this.out += `${name} `;
            }
        }
        this.estimatedLineLength = this.indent * 2 + 1;
        if (this.indent === 0) this.out += "\n";
        const className = getClassName(value);
        if (className !== "" && className !== "Object") this.out += `${className} `;
        this.out += "{\n";
        this.indent += 1;
        this.writeIndent();
    }

    private printTypedArray(value: Dynamic, cell: Cell): void {
        const name = typedArrayName(value) ?? "Uint8Array";
        const bytes = byteView(value);
        if (this.indent === 0 && bytes.length > 0) this.out += "\n";
        if (cell === "Uint8Array" && getClassName(value) === "Buffer") {
            if (bytes.length === 0 && this.indent === 0) this.out += "\n";
            this.out += "{\n";
            this.indent += 1;
            this.writeIndent();
            this.out += '"data": [';
            this.indent += 1;
            for (const byte of bytes) {
                this.out += "\n";
                this.writeIndent();
                this.out += `${byte},`;
            }
            this.indent = Math.max(0, this.indent - 1);
            if (bytes.length > 0) {
                this.out += "\n";
                this.writeIndent();
                this.out += "],\n";
            } else {
                this.out += "],\n";
            }
            this.writeIndent();
            this.out += '"type": "Buffer",\n';
            this.indent = Math.max(0, this.indent - 1);
            this.writeIndent();
            this.out += "}";
            if (this.indent === 0) this.out += "\n";
            return;
        }
        this.out += `${name} [`;
        if (bytes.length > 0) {
            const elements: ArrayLike<unknown> =
                name === "ArrayBuffer" || name === "DataView" || name === "Uint8ClampedArray" || name === "Uint8Array"
                    ? bytes
                    : (value as ArrayLike<unknown>);
            this.indent += 1;
            for (let i = 0; i < elements.length; i++) {
                this.out += "\n";
                this.writeIndent();
                this.out += `${typedElement(name, elements[i])},`;
            }
            this.indent = Math.max(0, this.indent - 1);
            this.out += "\n";
            this.writeIndent();
            this.out += "]";
            if (this.indent === 0) this.out += "\n";
        } else {
            this.out += "]";
        }
    }
}

function isPrimitiveTag(tag: Tag): boolean {
    return (
        tag === "String" ||
        tag === "Undefined" ||
        tag === "Double" ||
        tag === "Integer" ||
        tag === "Null" ||
        tag === "Boolean" ||
        tag === "Symbol" ||
        tag === "BigInt"
    );
}


function toUint32(value: unknown): number {
    return Number(value) >>> 0;
}



/**
 * Bun's `JestPrettyFormat`: what diffs (`DiffFormatter`) and snapshots print for `value`.
 * Containers print one entry per line with trailing commas, keys sorted and quoted; a value
 * printed alone keeps the newlines Bun writes around top-level containers.
 */
export function prettyFormat(value: unknown, options: PrettyFormatOptions = {}): string {
    const formatter = new PrettyFormatter(options.colors === true);
    formatter.quoteStrings = options.quoteStrings === true;
    formatter.format(prettyTag(value), value);
    return formatter.out;
}
