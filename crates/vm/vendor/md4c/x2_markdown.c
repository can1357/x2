/* Adapter for MD4C v0.6.0 (7fc1815a5eeba2af7d6120a76202bf59f3b6e6e4).
 * The MIT-licensed vendor sources carry x2 changes marked with comments.
 *
 * Events: blocks use their MD_BLOCKTYPE, spans use MD_SPANTYPE + 32, 64
 * closes the latest block/span, and text uses MD_TEXTTYPE + 80. Text and
 * attributes are length-prefixed; all integers are unsigned little-endian.
 * 88 is an unrecognized entity, whose original spelling is preserved in HTML.
 */
#include <stdint.h>
#include "md4c.h"
#include "entity.h"

typedef int (*Emit)(void *, const unsigned char *, size_t);
struct Output {
    Emit emit;
    void *userdata;
};

static int bytes(struct Output *out, const void *data, size_t size) {
    return size != 0 && out->emit(out->userdata, data, size);
}

static int byte(struct Output *out, unsigned char n) {
    return bytes(out, &n, 1);
}

static int number(struct Output *out, uint32_t n) {
    unsigned char data[] = { n & 255, (n >> 8) & 255, (n >> 16) & 255, n >> 24 };
    return bytes(out, data, sizeof(data));
}

static int string(struct Output *out, const char *text, MD_SIZE size) {
    return number(out, size) || bytes(out, text, size);
}

/* Bun/CommonMark numeric references use U+FFFD for invalid scalar values. */
static unsigned encode_utf8(unsigned c, char *buf) {
    if (!c || c > 0x10ffff || (c >= 0xd800 && c <= 0xdfff)) c = 0xfffd;
    if (c <= 0x7f) {
        buf[0] = (char)c;
        return 1;
    }
    if (c <= 0x7ff) {
        buf[0] = (char)(0xc0 | (c >> 6));
        buf[1] = (char)(0x80 | (c & 63));
        return 2;
    }
    if (c <= 0xffff) {
        buf[0] = (char)(0xe0 | (c >> 12));
        buf[1] = (char)(0x80 | ((c >> 6) & 63));
        buf[2] = (char)(0x80 | (c & 63));
        return 3;
    }
    buf[0] = (char)(0xf0 | (c >> 18));
    buf[1] = (char)(0x80 | ((c >> 12) & 63));
    buf[2] = (char)(0x80 | ((c >> 6) & 63));
    buf[3] = (char)(0x80 | (c & 63));
    return 4;
}

static MD_SIZE entity(const char *text, MD_SIZE size, char *buf) {
    if (size >= 4 && text[1] == '#') {
        MD_OFFSET i = 2;
        unsigned base = 10, cp = 0;
        if (text[i] == 'x' || text[i] == 'X') { base = 16; i++; }
        for (; i + 1 < size; i++) {
            unsigned digit = (unsigned char)text[i];
            if (digit >= '0' && digit <= '9') digit -= '0';
            else digit = (digit | 32) - 'a' + 10;
            cp = cp * base + digit;
            if (cp > 0x10ffff) break;
        }
        return encode_utf8(cp, buf);
    }
    const ENTITY *entry = entity_lookup(text, size);
    if (!entry) return 0;
    MD_SIZE n = encode_utf8(entry->codepoints[0], buf);
    if (entry->codepoints[1]) n += encode_utf8(entry->codepoints[1], buf + n);
    return n;
}

/* The attribute is sent as typed chunks so callback/React mode can use its
 * literal form while HTML can handle entity escaping in context. */
static int attribute(struct Output *out, MD_ATTRIBUTE attr) {
    if (string(out, attr.raw_text, attr.raw_size)) return 1;
    for (unsigned j = 0, start = 0; start < attr.size; j++) {
        unsigned end = attr.substr_offsets[j + 1];
        if (attr.substr_types[j] == MD_TEXT_ENTITY) {
            char decoded[8];
            MD_SIZE len = entity(attr.text + start, end - start, decoded);
            if (byte(out, 2) || string(out, attr.text + start, end - start) || string(out, decoded, len)) return 1;
        } else if (attr.substr_types[j] == MD_TEXT_NULLCHAR) {
            if (byte(out, 1) || string(out, "\xef\xbf\xbd", 3)) return 1;
        } else if (byte(out, 1) || string(out, attr.text + start, end - start)) {
            return 1;
        }
        start = end;
    }
    return byte(out, 0);
}

static int enter_block(MD_BLOCKTYPE type, void *detail, void *data) {
    struct Output *out = data;
    if (byte(out, (unsigned char)type)) return 1;
    switch (type) {
        case MD_BLOCK_UL:
            return byte(out, ((MD_BLOCK_UL_DETAIL *)detail)->is_tight != 0);
        case MD_BLOCK_OL: {
            const MD_BLOCK_OL_DETAIL *v = detail;
            return byte(out, v->is_tight != 0) || number(out, v->start);
        }
        case MD_BLOCK_LI: {
            const MD_BLOCK_LI_DETAIL *v = detail;
            return byte(out, v->is_task ? (v->task_mark == ' ' ? 1 : 2) : 0);
        }
        case MD_BLOCK_H:
            return byte(out, (unsigned char)((MD_BLOCK_H_DETAIL *)detail)->level);
        case MD_BLOCK_CODE:
            return attribute(out, ((MD_BLOCK_CODE_DETAIL *)detail)->lang);
        case MD_BLOCK_TH:
        case MD_BLOCK_TD:
            return byte(out, (unsigned char)((MD_BLOCK_TD_DETAIL *)detail)->align);
        default:
            return 0;
    }
}

static int leave_block(MD_BLOCKTYPE type, void *detail, void *data) {
    (void)type;
    (void)detail;
    return byte(data, 64);
}

static int enter_span(MD_SPANTYPE type, void *detail, void *data) {
    struct Output *out = data;
    if (byte(out, (unsigned char)(type + 32))) return 1;
    switch (type) {
        case MD_SPAN_A: {
            const MD_SPAN_A_DETAIL *v = detail;
            return byte(out, v->is_autolink != 0) || attribute(out, v->href) || attribute(out, v->title);
        }
        case MD_SPAN_IMG: {
            const MD_SPAN_IMG_DETAIL *v = detail;
            return attribute(out, v->src) || attribute(out, v->title);
        }
        case MD_SPAN_WIKILINK:
            return attribute(out, ((MD_SPAN_WIKILINK_DETAIL *)detail)->target);
        default:
            return 0;
    }
}

static int leave_span(MD_SPANTYPE type, void *detail, void *data) {
    (void)type;
    (void)detail;
    return byte(data, 64);
}

static int text(MD_TEXTTYPE type, const MD_CHAR *txt, MD_SIZE size, void *data) {
    struct Output *out = data;
    unsigned char code = (unsigned char)(80 + type);
    if (type == MD_TEXT_ENTITY) {
        char decoded[8];
        MD_SIZE len = entity(txt, size, decoded);
        if (len != 0) return byte(out, code) || string(out, decoded, len);
        code = 88;
    }
    return byte(out, code) || string(out, txt, size);
}

int x2_markdown_parse(const char *input, unsigned size, unsigned flags, Emit emit, void *userdata) {
    const MD_PARSER parser = { 0, flags, enter_block, leave_block, enter_span, leave_span, text, NULL, NULL };
    struct Output out = { emit, userdata };
    return md_parse(input, size, &parser, &out);
}
