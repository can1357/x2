#include "Python.h"
#include "../_ssl.h"

#include "openssl/err.h"
#include "openssl/bio.h"
#include "openssl/pem.h"
#include "openssl/x509.h"
#include "openssl/x509v3.h"
#include "openssl/ec.h"
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
#include "openssl/core_names.h"
#endif

/*[clinic input]
module _ssl
class _ssl.Certificate "PySSLCertificate *" "PySSLCertificate_Type"
[clinic start generated code]*/
/*[clinic end generated code: output=da39a3ee5e6b4b0d input=780fc647948cfffc]*/

#include "clinic/cert.c.h"

static PyObject *
newCertificate(PyTypeObject *type, X509 *cert, int upref)
{
    PySSLCertificate *self;

    assert(type != NULL && type->tp_alloc != NULL);
    assert(cert != NULL);

    self = (PySSLCertificate *) type->tp_alloc(type, 0);
    if (self == NULL) {
        return NULL;
    }
    if (upref == 1 && X509_up_ref(cert) != 1) {
        Py_DECREF(self);
        return _setSSLError(get_state_type(type), NULL, 0, __FILE__, __LINE__);
    }
    self->cert = cert;
    self->hash = -1;

    return (PyObject *) self;
}

static PyObject *
_PySSL_CertificateFromX509(_sslmodulestate *state, X509 *cert, int upref)
{
    return newCertificate(state->PySSLCertificate_Type, cert, upref);
}

static PyObject*
_PySSL_CertificateFromX509Stack(_sslmodulestate *state, STACK_OF(X509) *stack, int upref)
{
    int len, i;
    PyObject *result = NULL;

    len = sk_X509_num(stack);
    result = PyList_New(len);
    if (result == NULL) {
        return NULL;
    }
    for (i = 0; i < len; i++) {
        X509 *cert = sk_X509_value(stack, i);
        PyObject *ocert = _PySSL_CertificateFromX509(state, cert, upref);
        if (ocert == NULL) {
            Py_DECREF(result);
            return NULL;
        }
        PyList_SetItem(result, i, ocert);
    }
    return result;
}

/*[clinic input]
_ssl.Certificate.public_bytes
    format: int(c_default="PY_SSL_ENCODING_PEM") = Encoding.PEM

[clinic start generated code]*/

static PyObject *
_ssl_Certificate_public_bytes_impl(PySSLCertificate *self, int format)
/*[clinic end generated code: output=c01ddbb697429e12 input=4d38c45e874b0e64]*/
{
    BIO *bio;
    int retcode;
    PyObject *result;
    _sslmodulestate *state = get_state_cert(self);

    bio = BIO_new(BIO_s_mem());
    if (bio == NULL) {
        PyErr_SetString(state->PySSLErrorObject,
                        "failed to allocate BIO");
        return NULL;
    }
    switch(format) {
    case PY_SSL_ENCODING_PEM:
        retcode = PEM_write_bio_X509(bio, self->cert);
        break;
    case PY_SSL_ENCODING_PEM_AUX:
        retcode = PEM_write_bio_X509_AUX(bio, self->cert);
        break;
    case PY_SSL_ENCODING_DER:
        retcode = i2d_X509_bio(bio, self->cert);
        break;
    default:
        PyErr_SetString(PyExc_ValueError, "Unsupported format");
        BIO_free(bio);
        return NULL;
    }
    if (retcode != 1) {
        BIO_free(bio);
        _setSSLError(state, NULL, 0, __FILE__, __LINE__);
        return NULL;
    }
    if (format == PY_SSL_ENCODING_DER) {
        result = _PySSL_BytesFromBIO(state, bio);
    } else {
        result = _PySSL_UnicodeFromBIO(state, bio, "error");
    }
    BIO_free(bio);
    return result;
}


/*[clinic input]
_ssl.Certificate.get_info

[clinic start generated code]*/

static PyObject *
_ssl_Certificate_get_info_impl(PySSLCertificate *self)
/*[clinic end generated code: output=0f0deaac54f4408b input=ba2c1694b39d0778]*/
{
    return _decode_certificate(get_state_cert(self), self->cert);
}

static PyObject*
_x509name_print(_sslmodulestate *state, const X509_NAME *name,
                int indent, unsigned long flags)
{
    PyObject *res;
    BIO *biobuf;

    biobuf = BIO_new(BIO_s_mem());
    if (biobuf == NULL) {
        PyErr_SetString(PyExc_MemoryError, "failed to allocate BIO");
        return NULL;
    }

    if (X509_NAME_print_ex(biobuf, name, indent, flags) <= 0) {
        _setSSLError(state, NULL, 0, __FILE__, __LINE__);
        BIO_free(biobuf);
        return NULL;
    }
    res = _PySSL_UnicodeFromBIO(state, biobuf, "strict");
    BIO_free(biobuf);
    return res;
}

/* x2: certificate operations shared by the Node crypto and TLS APIs. */
static PyObject *
certificate_ssl_error(_sslmodulestate *state)
{
    return _setSSLError(state, NULL, 0, __FILE__, __LINE__);
}

static int
certificate_pem_space(unsigned char c)
{
    return c == ' ' || c == '\t' || c == '\r' || c == '\n' ||
           c == '\f' || c == '\v';
}

/* Normalize only the PEM envelope. OpenSSL still decodes the base64 and X509. */
static X509 *
certificate_read_pem(const char *data, Py_ssize_t length)
{
    static const char begin[] = "-----BEGIN CERTIFICATE-----";
    static const char end[] = "-----END CERTIFICATE-----";
    const char *limit = data + length;
    const char *body = data;
    while (limit - body >= (Py_ssize_t)(sizeof(begin) - 1) &&
           memcmp(body, begin, sizeof(begin) - 1) != 0) {
        const char *line = memchr(body, '\n', limit - body);
        if (line == NULL) {
            return NULL;
        }
        body = line + 1;
    }
    if (limit - body <= (Py_ssize_t)(sizeof(begin) - 1)) {
        return NULL;
    }
    body += sizeof(begin) - 1;
    if (!certificate_pem_space((unsigned char)*body)) {
        return NULL;
    }

    const char *p = body;
    int padding = 0, width = 0, rewrite = 0;
    Py_ssize_t count = 0;
    for (; p < limit; p++) {
        unsigned char c = (unsigned char)*p;
        if (c == '-' && limit - p >= (Py_ssize_t)(sizeof(end) - 1) &&
            memcmp(p, end, sizeof(end) - 1) == 0) {
            break;
        }
        if (certificate_pem_space(c)) {
            if (c == '\n' || c == '\r') {
                width = 0;
            } else {
                rewrite = 1;
            }
            continue;
        }
        if (c == '=') {
            if (++padding > 2) {
                return NULL;
            }
        } else if (padding || !((c >= 'A' && c <= 'Z') ||
                                (c >= 'a' && c <= 'z') ||
                                (c >= '0' && c <= '9') || c == '+' || c == '/')) {
            return NULL;
        }
        ++count;
        if (++width > 64) {
            rewrite = 1;
        }
    }
    if (p == limit || count == 0 || count % 4 != 0) {
        return NULL;
    }

    BIO *bio = rewrite ? BIO_new(BIO_s_mem()) : BIO_new_mem_buf(data, (int)length);
    if (bio == NULL) {
        return NULL;
    }
    if (!rewrite) {
        X509 *cert = PEM_read_bio_X509(bio, NULL, NULL, NULL);
        BIO_free(bio);
        if (cert != NULL) {
            return cert;
        }
        /* Some legal whitespace layouts need folding even on short lines. */
        ERR_clear_error();
        bio = BIO_new(BIO_s_mem());
        if (bio == NULL) {
            return NULL;
        }
    }

    char line[65];
    int used = 0;
    X509 *cert = NULL;
    if (BIO_puts(bio, begin) <= 0 || BIO_puts(bio, "\n") <= 0) {
        goto done;
    }
    for (const char *next = body; next < p; next++) {
        if (certificate_pem_space((unsigned char)*next)) {
            continue;
        }
        line[used++] = *next;
        if (used == 64) {
            line[used] = '\n';
            if (BIO_write(bio, line, used + 1) != used + 1) {
                goto done;
            }
            used = 0;
        }
    }
    if (used != 0) {
        line[used] = '\n';
        if (BIO_write(bio, line, used + 1) != used + 1) {
            goto done;
        }
    }
    if (BIO_puts(bio, end) > 0 && BIO_puts(bio, "\n") > 0) {
        cert = PEM_read_bio_X509(bio, NULL, NULL, NULL);
    }
done:
    BIO_free(bio);
    return cert;
}

static PyObject *
certificate_from_bytes(PyObject *cls, PyObject *arg)
{
    Py_buffer bytes;
    if (PyObject_GetBuffer(arg, &bytes, PyBUF_SIMPLE) < 0) {
        return NULL;
    }
    if (bytes.len > INT_MAX) {
        PyBuffer_Release(&bytes);
        PyErr_SetString(PyExc_OverflowError, "X509 certificate input is too large");
        return NULL;
    }

    ERR_clear_error();
    X509 *cert = NULL;
    if (bytes.len != 0) {
        const unsigned char *data = bytes.buf;
        cert = certificate_read_pem(bytes.buf, bytes.len);
        if (cert == NULL) {
            ERR_clear_error();
            cert = d2i_X509(NULL, &data, (long)bytes.len);
        }
    }
    PyBuffer_Release(&bytes);
    if (cert == NULL) {
        return certificate_ssl_error(get_state_type((PyTypeObject *)cls));
    }
    ERR_clear_error();
    PyObject *result = newCertificate((PyTypeObject *)cls, cert, 0);
    if (result == NULL) {
        X509_free(cert);
    }
    return result;
}

#define CERT_NAME_FLAGS (ASN1_STRFLGS_ESC_2253 | ASN1_STRFLGS_ESC_CTRL | \
                         ASN1_STRFLGS_UTF8_CONVERT | XN_FLAG_SEP_MULTILINE | XN_FLAG_FN_SN)

static PyObject *certificate_object_text(const ASN1_OBJECT *object, int numeric);

static PyObject *
certificate_name(PySSLCertificate *self, PyObject *args)
{
    int issuer, legacy;
    if (!PyArg_ParseTuple(args, "pp:_name", &issuer, &legacy)) {
        return NULL;
    }
    const X509_NAME *name = issuer ? X509_get_issuer_name(self->cert) :
                                      X509_get_subject_name(self->cert);
    int count = X509_NAME_entry_count(name);
    _sslmodulestate *state = get_state_cert(self);
    if (!legacy) {
        if (count == 0) {
            Py_RETURN_NONE;
        }
        return _x509name_print(state, name, 0, CERT_NAME_FLAGS);
    }

    PyObject *result = PyList_New(count);
    if (result == NULL) {
        return NULL;
    }
    for (int i = 0; i < count; i++) {
        X509_NAME_ENTRY *entry = X509_NAME_get_entry(name, i);
        ASN1_OBJECT *object = X509_NAME_ENTRY_get_object(entry);
        int nid = OBJ_obj2nid(object);
        const char *short_name = nid == NID_undef ? NULL : OBJ_nid2sn(nid);
        PyObject *key = short_name != NULL ? PyUnicode_FromString(short_name) :
                                             certificate_object_text(object, 1);
        if (key == NULL) {
            Py_DECREF(result);
            return PyErr_Occurred() ? NULL : certificate_ssl_error(state);
        }
        unsigned char *utf8 = NULL;
        int len = ASN1_STRING_to_UTF8(&utf8, X509_NAME_ENTRY_get_data(entry));
        PyObject *value = len >= 0 ?
            PyUnicode_DecodeUTF8((const char *)utf8, len, "replace") : NULL;
        OPENSSL_free(utf8);
        if (value == NULL) {
            Py_DECREF(key);
            Py_DECREF(result);
            return PyErr_Occurred() ? NULL : certificate_ssl_error(state);
        }
        PyObject *pair = PyTuple_Pack(2, key, value);
        Py_DECREF(key);
        Py_DECREF(value);
        if (pair == NULL) {
            Py_DECREF(result);
            return NULL;
        }
        PyList_SET_ITEM(result, i, pair);
    }
    return result;
}

static PyObject *
certificate_object_text(const ASN1_OBJECT *object, int numeric)
{
    char buf[128];
    int size = OBJ_obj2txt(buf, sizeof(buf), object, numeric);
    if (size <= 0) {
        return PyUnicode_FromString("");
    }
    if (size < (int)sizeof(buf)) {
        return PyUnicode_FromStringAndSize(buf, size);
    }
    if (size == INT_MAX) {
        return PyErr_NoMemory();
    }
    char *text = PyMem_Malloc((size_t)size + 1);
    if (text == NULL) {
        return PyErr_NoMemory();
    }
    int written = OBJ_obj2txt(text, size + 1, object, numeric);
    PyObject *result = written == size ? PyUnicode_FromStringAndSize(text, size) : PyUnicode_FromString("");
    PyMem_Free(text);
    return result;
}

static int
certificate_bio_write(BIO *bio, const char *data, int size)
{
    return size == 0 || BIO_write(bio, data, size) == size;
}

/* Keep delimiter characters out of names, even when third parties split on commas. */
static int
certificate_print_alt_value(BIO *bio, const char *data, int size,
                            int utf8, const char *prefix)
{
    int quoted = 0;
    for (int i = 0; i < size; i++) {
        unsigned char c = (unsigned char)data[i];
        if (c < ' ' || c == 0x7f || (!utf8 && c > '~') ||
            c == ',' || c == '\'' || c == '"' || c == '\\') {
            quoted = 1;
            break;
        }
    }
    if ((quoted && BIO_puts(bio, "\"") <= 0) ||
        (prefix != NULL && BIO_printf(bio, "%s:", prefix) <= 0)) {
        return 0;
    }
    if (!quoted) {
        return certificate_bio_write(bio, data, size);
    }
    for (int i = 0; i < size; i++) {
        unsigned char c = (unsigned char)data[i];
        if (c == '"' || c == '\\') {
            if (BIO_puts(bio, c == '"' ? "\\\"" : "\\\\") <= 0) {
                return 0;
            }
        } else if (c >= ' ' && c != 0x7f && c != ',' && (c <= '~' || utf8)) {
            if (!certificate_bio_write(bio, data + i, 1)) {
                return 0;
            }
        } else if (BIO_printf(bio, "\\u%04x", (unsigned)c) <= 0) {
            return 0;
        }
    }
    return BIO_puts(bio, "\"") > 0;
}

static PyObject *
certificate_general_name(_sslmodulestate *state, const GENERAL_NAME *name)
{
    const char *label, *prefix = NULL;
    const ASN1_STRING *string = NULL;
    PyObject *value = NULL;
    BIO *bio = NULL, *directory = NULL;
    int utf8 = 0, ok = 0;
    switch (name->type) {
    case GEN_DNS:
        label = "DNS";
        string = name->d.dNSName;
        break;
    case GEN_EMAIL:
        label = "email";
        string = name->d.rfc822Name;
        break;
    case GEN_URI:
        label = "URI";
        string = name->d.uniformResourceIdentifier;
        break;
    case GEN_DIRNAME:
        label = "DirName";
        utf8 = 1;
        directory = BIO_new(BIO_s_mem());
        if (directory == NULL) {
            return PyErr_NoMemory();
        }
        if (X509_NAME_print_ex(directory, name->d.dirn, 0,
                XN_FLAG_RFC2253 & ~ASN1_STRFLGS_ESC_MSB & ~ASN1_STRFLGS_ESC_CTRL) < 0) {
            BIO_free(directory);
            return certificate_ssl_error(state);
        }
        break;
    case GEN_IPADD: {
        label = "IP Address";
        const ASN1_OCTET_STRING *ip = name->d.iPAddress;
        const unsigned char *b = ASN1_STRING_get0_data(ip);
        int size = ASN1_STRING_length(ip);
        if (size == 4) {
            value = PyUnicode_FromFormat("%u.%u.%u.%u", (unsigned)b[0],
                                         (unsigned)b[1], (unsigned)b[2], (unsigned)b[3]);
        } else if (size == 16) {
            char text[40];
            PyOS_snprintf(text, sizeof(text), "%X:%X:%X:%X:%X:%X:%X:%X",
                          (unsigned)b[0] << 8 | b[1], (unsigned)b[2] << 8 | b[3],
                          (unsigned)b[4] << 8 | b[5], (unsigned)b[6] << 8 | b[7],
                          (unsigned)b[8] << 8 | b[9], (unsigned)b[10] << 8 | b[11],
                          (unsigned)b[12] << 8 | b[13], (unsigned)b[14] << 8 | b[15]);
            value = PyUnicode_FromString(text);
        } else {
            value = PyUnicode_FromString("<invalid>");
        }
        goto result;
    }
    case GEN_RID:
        label = "Registered ID";
        value = certificate_object_text(name->d.registeredID, 1);
        goto result;
    case GEN_OTHERNAME: {
        label = "othername";
        const OTHERNAME *other = name->d.otherName;
        switch (OBJ_obj2nid(other->type_id)) {
#ifdef NID_id_on_SmtpUTF8Mailbox
        case NID_id_on_SmtpUTF8Mailbox: prefix = "SmtpUTF8Mailbox"; break;
#endif
#ifdef NID_XmppAddr
        case NID_XmppAddr: prefix = "XmppAddr"; break;
#endif
#ifdef NID_SRVName
        case NID_SRVName: prefix = "SRVName"; break;
#endif
        case NID_ms_upn: prefix = "UPN"; break;
#ifdef NID_NAIRealm
        case NID_NAIRealm: prefix = "NAIRealm"; break;
#endif
        }
        utf8 = prefix != NULL && strcmp(prefix, "SRVName") != 0;
        if (prefix == NULL || ASN1_TYPE_get(other->value) !=
                (utf8 ? V_ASN1_UTF8STRING : V_ASN1_IA5STRING)) {
            value = PyUnicode_FromString("<unsupported>");
            goto result;
        }
        string = other->value->value.asn1_string;
        break;
    }
    case GEN_X400:
        label = "X400Name";
        value = PyUnicode_FromString("<unsupported>");
        goto result;
    default: /* GEN_EDIPARTY */
        label = "EdiPartyName";
        value = PyUnicode_FromString("<unsupported>");
        goto result;
    }

    bio = BIO_new(BIO_s_mem());
    if (bio == NULL) {
        BIO_free(directory);
        return PyErr_NoMemory();
    }
    if (directory != NULL) {
        char *data = NULL;
        long size = BIO_get_mem_data(directory, &data);
        if (size >= 0 && size <= INT_MAX) {
            ok = certificate_print_alt_value(bio, data, (int)size, utf8, NULL);
        }
        BIO_free(directory);
    } else {
        ok = certificate_print_alt_value(bio, (const char *)ASN1_STRING_get0_data(string),
                                         ASN1_STRING_length(string), utf8, prefix);
    }
    if (ok) {
        value = BIO_ctrl_pending(bio) == 0 ? PyUnicode_FromString("") :
            _PySSL_UnicodeFromBIO(state, bio, "replace");
    }
    BIO_free(bio);
    if (!ok) {
        return certificate_ssl_error(state);
    }
result:
    return value == NULL ? NULL : Py_BuildValue("(sN)", label, value);
}

static PyObject *
certificate_alt_names(PySSLCertificate *self, PyObject *access)
{
    int is_access = PyObject_IsTrue(access);
    if (is_access < 0) {
        return NULL;
    }
    int nid = is_access ? NID_info_access : NID_subject_alt_name;
    int index = X509_get_ext_by_NID(self->cert, nid, -1);
    if (index < 0) {
        Py_RETURN_NONE;
    }
    void *entries = X509V3_EXT_d2i(X509_get_ext(self->cert, index));
    if (entries == NULL) {
        ERR_clear_error();
        Py_RETURN_NONE;
    }
    _sslmodulestate *state = get_state_cert(self);
    int count = is_access ? sk_ACCESS_DESCRIPTION_num(entries) : sk_GENERAL_NAME_num(entries);
    PyObject *list = PyList_New(count);
    if (list != NULL) {
        for (int i = 0; i < count; i++) {
            ACCESS_DESCRIPTION *desc = is_access ? sk_ACCESS_DESCRIPTION_value(entries, i) : NULL;
            const GENERAL_NAME *name = is_access ? desc->location : sk_GENERAL_NAME_value(entries, i);
            PyObject *item = certificate_general_name(state, name);
            if (item != NULL && is_access) {
                PyObject *method = certificate_object_text(desc->method, 0);
                PyObject *label = method == NULL ? NULL :
                    PyUnicode_FromFormat("%U - %U", method, PyTuple_GET_ITEM(item, 0));
                Py_XDECREF(method);
                PyObject *pair = label == NULL ? NULL :
                    PyTuple_Pack(2, label, PyTuple_GET_ITEM(item, 1));
                Py_XDECREF(label);
                Py_DECREF(item);
                item = pair;
            }
            if (item == NULL) {
                Py_CLEAR(list);
                break;
            }
            PyList_SET_ITEM(list, i, item);
        }
    }
    if (is_access) {
        AUTHORITY_INFO_ACCESS_free(entries);
    } else {
        GENERAL_NAMES_free(entries);
    }
    return list;
}

static PyObject *
certificate_validity(PySSLCertificate *self, PyObject *arg)
{
    int end = PyObject_IsTrue(arg);
    if (end < 0) {
        return NULL;
    }
    const ASN1_TIME *time = end ? X509_get0_notAfter(self->cert) :
                                 X509_get0_notBefore(self->cert);
    BIO *bio = BIO_new(BIO_s_mem());
    if (bio == NULL) {
        return PyErr_NoMemory();
    }
    _sslmodulestate *state = get_state_cert(self);
    ASN1_TIME_print(bio, time);
    PyObject *text = _PySSL_UnicodeFromBIO(state, bio, "strict");
    BIO_free(bio);
    if (text == NULL) {
        return NULL;
    }
    struct tm tm;
    if (!ASN1_TIME_to_tm(time, &tm)) {
        ERR_clear_error();
        return Py_BuildValue("(NO)", text, Py_None);
    }
    return Py_BuildValue("(N(iiiiii))", text, tm.tm_year + 1900, tm.tm_mon,
                         tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec);
}

static PyObject *
certificate_serial_number(PySSLCertificate *self, PyObject *Py_UNUSED(ignored))
{
    BIGNUM *number = ASN1_INTEGER_to_BN(X509_get0_serialNumber(self->cert), NULL);
    char *hex = number == NULL ? NULL : BN_bn2hex(number);
    BN_free(number);
    if (hex == NULL) {
        return certificate_ssl_error(get_state_cert(self));
    }
    PyObject *result = PyUnicode_FromString(hex);
    OPENSSL_free(hex);
    return result;
}

static PyObject *
certificate_fingerprint(PySSLCertificate *self, PyObject *arg)
{
    long algorithm = PyLong_AsLong(arg);
    const EVP_MD *digest = algorithm == 1 ? EVP_sha1() :
        algorithm == 256 ? EVP_sha256() : algorithm == 512 ? EVP_sha512() : NULL;
    if (digest == NULL) {
        if (!PyErr_Occurred()) {
            PyErr_SetString(PyExc_ValueError, "Unsupported certificate fingerprint algorithm");
        }
        return NULL;
    }
    unsigned char hash[EVP_MAX_MD_SIZE];
    unsigned int size;
    if (X509_digest(self->cert, digest, hash, &size) != 1) {
        return certificate_ssl_error(get_state_cert(self));
    }
    char hex[3 * EVP_MAX_MD_SIZE];
    const char digits[] = "0123456789ABCDEF";
    for (unsigned int i = 0; i < size; i++) {
        hex[3 * i] = digits[hash[i] >> 4];
        hex[3 * i + 1] = digits[hash[i] & 15];
        hex[3 * i + 2] = ':';
    }
    return PyUnicode_FromStringAndSize(hex, 3 * (Py_ssize_t)size - 1);
}

static PyObject *
certificate_signature_algorithm(PySSLCertificate *self, PyObject *arg)
{
    int numeric = PyObject_IsTrue(arg);
    if (numeric < 0) {
        return NULL;
    }
    if (numeric) {
        const X509_ALGOR *algorithm = NULL;
        const ASN1_OBJECT *object = NULL;
        X509_get0_signature(NULL, &algorithm, self->cert);
        X509_ALGOR_get0(&object, NULL, NULL, algorithm);
        return certificate_object_text(object, 1);
    }
    int nid = X509_get_signature_nid(self->cert);
    const char *name = nid == NID_undef ? NULL : OBJ_nid2ln(nid);
    return name == NULL ? Py_NewRef(Py_None) : PyUnicode_FromString(name);
}

static PyObject *
certificate_key_usage(PySSLCertificate *self, PyObject *Py_UNUSED(ignored))
{
    EXTENDED_KEY_USAGE *usage = X509_get_ext_d2i(self->cert, NID_ext_key_usage, NULL, NULL);
    if (usage == NULL) {
        ERR_clear_error();
        Py_RETURN_NONE;
    }
    int count = sk_ASN1_OBJECT_num(usage);
    PyObject *list = PyList_New(count);
    if (list != NULL) {
        for (int i = 0; i < count; i++) {
            PyObject *oid = certificate_object_text(sk_ASN1_OBJECT_value(usage, i), 1);
            if (oid == NULL) {
                Py_CLEAR(list);
                break;
            }
            PyList_SET_ITEM(list, i, oid);
        }
    }
    EXTENDED_KEY_USAGE_free(usage);
    return list;
}

static PyObject *
certificate_is_ca(PySSLCertificate *self, PyObject *Py_UNUSED(ignored))
{
    int ca = X509_check_ca(self->cert);
    ERR_clear_error();
    return PyBool_FromLong(ca == 1);
}

static PyObject *
certificate_check_name(PySSLCertificate *self, PyObject *args)
{
    int kind;
    const char *name;
    Py_ssize_t length;
    unsigned int flags;
    if (!PyArg_ParseTuple(args, "is#I:_check_name", &kind, &name, &length, &flags)) {
        return NULL;
    }
    if ((length == 0 && kind != 1) || memchr(name, 0, length) != NULL) {
        Py_RETURN_FALSE;  /* invalid name; None means no match */
    }
    char *matching = NULL;
    ERR_clear_error();
    int matched = kind == 0 ? X509_check_host(self->cert, name, length, flags, &matching) :
        kind == 1 ? X509_check_email(self->cert, name, length, flags) :
                    X509_check_ip_asc(self->cert, name, flags);
    PyObject *result;
    if (matched == 1) {
        result = PyUnicode_FromString(matching != NULL ? matching : name);
    } else if (matched == 0) {
        result = Py_NewRef(Py_None);
    } else if (matched == -2 || kind == 2) {
        result = Py_NewRef(Py_False);
    } else {
        result = certificate_ssl_error(get_state_cert(self));
    }
    OPENSSL_free(matching);
    ERR_clear_error();
    return result;
}

static PyObject *
certificate_check_issued(PySSLCertificate *self, PyObject *issuer)
{
    if (Py_TYPE(issuer) != Py_TYPE(self)) {
        PyErr_SetString(PyExc_TypeError, "issuer must be an _ssl.Certificate");
        return NULL;
    }
    int status = X509_check_issued(((PySSLCertificate *)issuer)->cert, self->cert);
    ERR_clear_error();
    return PyBool_FromLong(status == X509_V_OK);
}

static PyObject *
certificate_same(PySSLCertificate *self, PyObject *other)
{
    return PyBool_FromLong(Py_TYPE(other) == Py_TYPE(self) &&
        X509_cmp(self->cert, ((PySSLCertificate *)other)->cert) == 0);
}

/* Each capsule takes an owned EVP_PKEY reference. In particular a detached
 * public key remains usable after both its certificate and socket are freed. */
#define CERT_KEY_CAPSULE "_ssl.Certificate.EVP_PKEY"

static void
certificate_key_free(PyObject *capsule)
{
    EVP_PKEY_free(PyCapsule_GetPointer(capsule, CERT_KEY_CAPSULE));
}

static PyObject *
certificate_wrap_key(PyObject *cls, EVP_PKEY *key)
{
    if (key == NULL) {
        return certificate_ssl_error(get_state_type((PyTypeObject *)cls));
    }
    ERR_clear_error();
    PyObject *capsule = PyCapsule_New(key, CERT_KEY_CAPSULE, certificate_key_free);
    if (capsule == NULL) {
        EVP_PKEY_free(key);
    }
    return capsule;
}

static PyObject *
certificate_public_key(PySSLCertificate *self, PyObject *Py_UNUSED(ignored))
{
    ERR_clear_error();
    return certificate_wrap_key((PyObject *)Py_TYPE(self), X509_get_pubkey(self->cert));
}

static PyObject *
certificate_verify_key(PySSLCertificate *self, PyObject *args)
{
    PyObject *capsule;
    int private;
    if (!PyArg_ParseTuple(args, "Op:_verify_key", &capsule, &private)) {
        return NULL;
    }
    EVP_PKEY *key = PyCapsule_GetPointer(capsule, CERT_KEY_CAPSULE);
    if (key == NULL) {
        return NULL;
    }
    ERR_clear_error();
    int valid = private ? X509_check_private_key(self->cert, key) :
                          X509_verify(self->cert, key);
    ERR_clear_error();
    return PyBool_FromLong(valid == 1);
}

static EVP_PKEY *
certificate_extract_public(EVP_PKEY *key)
{
    unsigned char *der = NULL;
    int length = i2d_PUBKEY(key, &der);
    const unsigned char *input = der;
    EVP_PKEY *public_key = length > 0 ? d2i_PUBKEY(NULL, &input, length) : NULL;
    OPENSSL_free(der);
    return public_key;
}

static PyObject *
certificate_public_from_key(PyObject *cls, PyObject *capsule)
{
    EVP_PKEY *key = PyCapsule_GetPointer(capsule, CERT_KEY_CAPSULE);
    if (key == NULL) {
        return NULL;
    }
    ERR_clear_error();
    return certificate_wrap_key(cls, certificate_extract_public(key));
}

static int
certificate_key_password(char *out, int size, int writing, void *opaque)
{
    const Py_buffer *phrase = opaque;
    if (phrase->len > size) {
        return -1;
    }
    if (phrase->len != 0) {
        memcpy(out, phrase->buf, phrase->len);
    }
    return (int)phrase->len;
}

static PyObject *
certificate_load_key(PyObject *cls, PyObject *args)
{
    Py_buffer data, passphrase;
    int private, pem;
    const char *type;
    if (!PyArg_ParseTuple(args, "y*ppsy*:_load_key", &data, &private, &pem, &type, &passphrase)) {
        return NULL;
    }
    EVP_PKEY *key = NULL;
    ERR_clear_error();
    if (data.len > 0 && data.len <= INT_MAX) {
        const unsigned char *bytes = data.buf;
        if (pem) {
            BIO *bio = BIO_new_mem_buf(bytes, (int)data.len);
            if (bio != NULL) {
                if (!private) {
                    key = PEM_read_bio_PUBKEY(bio, NULL, certificate_key_password, &passphrase);
                    if (key == NULL) {
                        ERR_clear_error();
                        BIO_reset(bio);
                        unsigned char *rsa = NULL;
                        long len = 0;
                        if (PEM_bytes_read_bio(&rsa, &len, NULL, PEM_STRING_RSA_PUBLIC,
                                               bio, certificate_key_password, &passphrase)) {
                            const unsigned char *p = rsa;
                            key = d2i_PublicKey(EVP_PKEY_RSA, NULL, &p, len);
                            OPENSSL_free(rsa);
                        }
                    }
                    if (key == NULL) {
                        ERR_clear_error();
                        BIO_reset(bio);
                        X509 *cert = PEM_read_bio_X509(bio, NULL, NULL, NULL);
                        if (cert != NULL) {
                            key = X509_get_pubkey(cert);
                            X509_free(cert);
                        }
                    }
                }
                if (key == NULL) {
                    ERR_clear_error();
                    BIO_reset(bio);
                    key = PEM_read_bio_PrivateKey(bio, NULL, certificate_key_password, &passphrase);
                    if (key != NULL && !private) {
                        EVP_PKEY *public_key = certificate_extract_public(key);
                        EVP_PKEY_free(key);
                        key = public_key;
                    }
                }
                BIO_free(bio);
            }
        } else if (private) {
            if (strcmp(type, "pkcs8") == 0) {
                PKCS8_PRIV_KEY_INFO *info = d2i_PKCS8_PRIV_KEY_INFO(NULL, &bytes, (long)data.len);
                if (info != NULL) {
                    key = EVP_PKCS82PKEY(info);
                    PKCS8_PRIV_KEY_INFO_free(info);
                } else if (passphrase.len != 0) {
                    ERR_clear_error();
                    BIO *bio = BIO_new_mem_buf(data.buf, (int)data.len);
                    if (bio != NULL) {
                        key = d2i_PKCS8PrivateKey_bio(bio, NULL, certificate_key_password, &passphrase);
                        BIO_free(bio);
                    }
                }
            } else {
                int id = strcmp(type, "sec1") == 0 ? EVP_PKEY_EC : EVP_PKEY_RSA;
                key = d2i_PrivateKey(id, NULL, &bytes, (long)data.len);
            }
        } else if (strcmp(type, "pkcs1") == 0) {
            key = d2i_PublicKey(EVP_PKEY_RSA, NULL, &bytes, (long)data.len);
            if (key == NULL) {
                ERR_clear_error();
                bytes = data.buf;
                EVP_PKEY *private_key = d2i_PrivateKey(EVP_PKEY_RSA, NULL, &bytes, (long)data.len);
                if (private_key != NULL) {
                    key = certificate_extract_public(private_key);
                    EVP_PKEY_free(private_key);
                }
            }
        } else {
            key = d2i_PUBKEY(NULL, &bytes, (long)data.len);
        }
    }
    PyBuffer_Release(&passphrase);
    PyBuffer_Release(&data);
    return certificate_wrap_key(cls, key);
}

static PyObject *
certificate_key_bytes(PyObject *cls, PyObject *args)
{
    PyObject *capsule;
    int private, pem;
    const char *type;
    const char *cipher_name;
    Py_buffer passphrase;
    if (!PyArg_ParseTuple(args, "Oppszy*:_key_bytes", &capsule, &private, &pem,
                          &type, &cipher_name, &passphrase)) {
        return NULL;
    }
    EVP_PKEY *key = PyCapsule_GetPointer(capsule, CERT_KEY_CAPSULE);
    if (key == NULL) {
        PyBuffer_Release(&passphrase);
        return NULL;
    }
    _sslmodulestate *state = get_state_type((PyTypeObject *)cls);
    const EVP_CIPHER *cipher = cipher_name == NULL ? NULL : EVP_get_cipherbyname(cipher_name);
    if (cipher_name != NULL && cipher == NULL) {
        PyBuffer_Release(&passphrase);
        PyErr_SetString(PyExc_ValueError, "Unknown key encryption cipher");
        return NULL;
    }
    BIO *bio = BIO_new(BIO_s_mem());
    if (bio == NULL) {
        PyBuffer_Release(&passphrase);
        return PyErr_NoMemory();
    }
    ERR_clear_error();
    int ok = 0;
    if (private && strcmp(type, "pkcs8") == 0) {
        ok = pem ? PEM_write_bio_PKCS8PrivateKey(bio, key, cipher, NULL, 0,
                                                certificate_key_password, &passphrase) :
                   i2d_PKCS8PrivateKey_bio(bio, key, cipher, NULL, 0,
                                          certificate_key_password, &passphrase);
    } else if (private) {
        ok = pem ? PEM_write_bio_PrivateKey_traditional(bio, key, cipher, NULL, 0,
                                                        certificate_key_password, &passphrase) :
                   i2d_PrivateKey_bio(bio, key);
    } else if (strcmp(type, "pkcs1") == 0) {
        unsigned char *der = NULL;
        int len = i2d_PublicKey(key, &der);
        if (len > 0) {
            ok = pem ? PEM_write_bio(bio, PEM_STRING_RSA_PUBLIC, "", der, len) > 0 :
                       BIO_write(bio, der, len) == len;
        }
        OPENSSL_free(der);
    } else {
        ok = pem ? PEM_write_bio_PUBKEY(bio, key) : i2d_PUBKEY_bio(bio, key);
    }
    PyBuffer_Release(&passphrase);
    PyObject *result = ok > 0 ? (pem ? _PySSL_UnicodeFromBIO(state, bio, "strict") :
                                      _PySSL_BytesFromBIO(state, bio)) :
                               certificate_ssl_error(state);
    BIO_free(bio);
    return result;
}

static PyObject *
certificate_bn_hex(const BIGNUM *number)
{
    char *hex = number == NULL ? NULL : BN_bn2hex(number);
    if (hex == NULL) {
        return PyErr_NoMemory();
    }
    PyObject *text = PyUnicode_FromString(hex);
    OPENSSL_free(hex);
    return text;
}

static PyObject *
certificate_key_info(PyObject *cls, PyObject *capsule)
{
    EVP_PKEY *key = PyCapsule_GetPointer(capsule, CERT_KEY_CAPSULE);
    if (key == NULL) {
        return NULL;
    }
    int id = EVP_PKEY_base_id(key);
    int bits = EVP_PKEY_bits(key);
    switch (id) {
    case EVP_PKEY_RSA:
    case EVP_PKEY_RSA_PSS: {
        const char *kind = id == EVP_PKEY_RSA ? "rsa" : "rsa-pss";
        const BIGNUM *n, *e;
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
        BIGNUM *modulus = NULL, *exponent = NULL;
        int ok = EVP_PKEY_get_bn_param(key, OSSL_PKEY_PARAM_RSA_N, &modulus) &&
                 EVP_PKEY_get_bn_param(key, OSSL_PKEY_PARAM_RSA_E, &exponent);
        n = modulus;
        e = exponent;
#else
        const RSA *rsa = EVP_PKEY_get0_RSA(key);
        int ok = rsa != NULL;
        n = e = NULL;
        if (ok) {
            RSA_get0_key(rsa, &n, &e, NULL);
        }
#endif
        PyObject *n_hex = ok ? certificate_bn_hex(n) : NULL;
        PyObject *e_hex = n_hex != NULL ? certificate_bn_hex(e) : NULL;
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
        BN_free(modulus);
        BN_free(exponent);
#endif
        if (n_hex == NULL || e_hex == NULL) {
            Py_XDECREF(n_hex);
            Py_XDECREF(e_hex);
            return PyErr_Occurred() ? NULL : certificate_ssl_error(get_state_type((PyTypeObject *)cls));
        }
        return Py_BuildValue("(siNN)", kind, bits, n_hex, e_hex);
    }
    case EVP_PKEY_EC: {
        int curve = NID_undef;
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
        char group[128];
        if (EVP_PKEY_get_group_name(key, group, sizeof(group), NULL)) {
            curve = OBJ_txt2nid(group);
            if (curve == NID_undef) {
                curve = EC_curve_nist2nid(group);
            }
        }
#else
        const EC_KEY *ec = EVP_PKEY_get0_EC_KEY(key);
        const EC_GROUP *group = ec == NULL ? NULL : EC_KEY_get0_group(ec);
        if (group != NULL) {
            curve = EC_GROUP_get_curve_name(group);
        }
#endif
        ERR_clear_error();
        return Py_BuildValue("(sizz)", "ec", bits,
                             curve == NID_undef ? NULL : OBJ_nid2sn(curve),
                             curve == NID_undef ? NULL : EC_curve_nid2nist(curve));
    }
    }
    const char *kind = NULL;
    switch (id) {
    case EVP_PKEY_DSA: kind = "dsa"; break;
    case EVP_PKEY_DH:
    case EVP_PKEY_DHX: kind = "dh"; break;
    case EVP_PKEY_ED25519: kind = "ed25519"; break;
    case EVP_PKEY_ED448: kind = "ed448"; break;
    case EVP_PKEY_X25519: kind = "x25519"; break;
    case EVP_PKEY_X448: kind = "x448"; break;
    }
    return Py_BuildValue("(ziOO)", kind, bits, Py_None, Py_None);
}

static PyObject *
certificate_key_point(PySSLCertificate *self, PyObject *Py_UNUSED(ignored))
{
    ASN1_BIT_STRING *point = X509_get0_pubkey_bitstr(self->cert);
    return PyBytes_FromStringAndSize((const char *)ASN1_STRING_get0_data(point),
                                     ASN1_STRING_length(point));
}

static PyObject *
certificate_keys_equal(PyObject *cls, PyObject *args)
{
    PyObject *left, *right;
    if (!PyArg_ParseTuple(args, "OO:_keys_equal", &left, &right)) {
        return NULL;
    }
    EVP_PKEY *a = PyCapsule_GetPointer(left, CERT_KEY_CAPSULE);
    if (a == NULL) {
        return NULL;
    }
    EVP_PKEY *b = PyCapsule_GetPointer(right, CERT_KEY_CAPSULE);
    if (b == NULL) {
        return NULL;
    }
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
    int equal = EVP_PKEY_eq(a, b);
#else
    int equal = EVP_PKEY_cmp(a, b);
#endif
    ERR_clear_error();
    return PyBool_FromLong(equal == 1);
}

/* ************************************************************************
 * PySSLCertificate_Type
 */

#define PySSLCertificate_CAST(op)   ((PySSLCertificate *)(op))

static PyObject *
certificate_repr(PyObject *op)
{
    PyObject *osubject, *result;
    PySSLCertificate *self = PySSLCertificate_CAST(op);

    /* subject string is ASCII encoded, UTF-8 chars are quoted */
    osubject = _x509name_print(
        get_state_cert(self),
        X509_get_subject_name(self->cert),
        0,
        XN_FLAG_RFC2253
    );
    if (osubject == NULL)
        return NULL;
    result = PyUnicode_FromFormat(
        "<%s '%U'>",
        Py_TYPE(self)->tp_name, osubject
    );
    Py_DECREF(osubject);
    return result;
}

static Py_hash_t
certificate_hash(PyObject *op)
{
    PySSLCertificate *self = PySSLCertificate_CAST(op);
    if (self->hash == (Py_hash_t)-1) {
        unsigned long hash;
        hash = X509_subject_name_hash(self->cert);
        if ((Py_hash_t)hash == (Py_hash_t)-1) {
            self->hash = -2;
        } else {
            self->hash = (Py_hash_t)hash;
        }
    }
    return self->hash;
}

static PyObject *
certificate_richcompare(PyObject *lhs, PyObject *rhs, int op)
{
    int cmp;
    PySSLCertificate *self = PySSLCertificate_CAST(lhs);
    _sslmodulestate *state = get_state_cert(self);

    if (Py_TYPE(rhs) != state->PySSLCertificate_Type) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    /* only support == and != */
    if ((op != Py_EQ) && (op != Py_NE)) {
        Py_RETURN_NOTIMPLEMENTED;
    }
    cmp = X509_cmp(self->cert, ((PySSLCertificate*)rhs)->cert);
    if (((op == Py_EQ) && (cmp == 0)) || ((op == Py_NE) && (cmp != 0))) {
        Py_RETURN_TRUE;
    } else {
        Py_RETURN_FALSE;
    }
}

static void
certificate_dealloc(PyObject *op)
{
    PySSLCertificate *self = PySSLCertificate_CAST(op);
    PyTypeObject *tp = Py_TYPE(self);
    X509_free(self->cert);
    (void)Py_TYPE(self)->tp_free(self);
    Py_DECREF(tp);
}

static PyMethodDef certificate_methods[] = {
    /* methods */
    _SSL_CERTIFICATE_PUBLIC_BYTES_METHODDEF
    _SSL_CERTIFICATE_GET_INFO_METHODDEF
    {"_from_bytes", certificate_from_bytes, METH_O | METH_CLASS, NULL},
    {"_name", (PyCFunction)certificate_name, METH_VARARGS, NULL},
    {"_alt_names", (PyCFunction)certificate_alt_names, METH_O, NULL},
    {"_validity", (PyCFunction)certificate_validity, METH_O, NULL},
    {"_serial_number", (PyCFunction)certificate_serial_number, METH_NOARGS, NULL},
    {"_fingerprint", (PyCFunction)certificate_fingerprint, METH_O, NULL},
    {"_signature_algorithm", (PyCFunction)certificate_signature_algorithm, METH_O, NULL},
    {"_key_usage", (PyCFunction)certificate_key_usage, METH_NOARGS, NULL},
    {"_is_ca", (PyCFunction)certificate_is_ca, METH_NOARGS, NULL},
    {"_check_name", (PyCFunction)certificate_check_name, METH_VARARGS, NULL},
    {"_check_issued", (PyCFunction)certificate_check_issued, METH_O, NULL},
    {"_same", (PyCFunction)certificate_same, METH_O, NULL},
    {"_public_key", (PyCFunction)certificate_public_key, METH_NOARGS, NULL},
    {"_verify_key", (PyCFunction)certificate_verify_key, METH_VARARGS, NULL},
    {"_load_key", certificate_load_key, METH_VARARGS | METH_CLASS, NULL},
    {"_public_from_key", certificate_public_from_key, METH_O | METH_CLASS, NULL},
    {"_key_bytes", certificate_key_bytes, METH_VARARGS | METH_CLASS, NULL},
    {"_key_info", certificate_key_info, METH_O | METH_CLASS, NULL},
    {"_key_point", (PyCFunction)certificate_key_point, METH_NOARGS, NULL},
    {"_keys_equal", certificate_keys_equal, METH_VARARGS | METH_CLASS, NULL},
    {NULL, NULL}
};

static PyType_Slot PySSLCertificate_slots[] = {
    {Py_tp_dealloc, certificate_dealloc},
    {Py_tp_repr, certificate_repr},
    {Py_tp_hash, certificate_hash},
    {Py_tp_richcompare, certificate_richcompare},
    {Py_tp_methods, certificate_methods},
    {0, 0},
};

static PyType_Spec PySSLCertificate_spec = {
    "_ssl.Certificate",
    sizeof(PySSLCertificate),
    0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_DISALLOW_INSTANTIATION | Py_TPFLAGS_IMMUTABLETYPE,
    PySSLCertificate_slots,
};
