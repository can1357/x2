/* OpenSSL operations used by node:tls on an _SSLSocket backed by memory BIOs. */
#include <limits.h>
#include <openssl/ec.h>

static PyObject *
x2_tls_certificate(PySSLSocket *self, PyObject *arg)
{
    int peer = PyObject_IsTrue(arg);
    if (peer < 0) return NULL;
    PyObject *result = NULL;
    Py_BEGIN_CRITICAL_SECTION(self);
    X509 *cert = peer ? SSL_get_peer_certificate(self->ssl) : SSL_get_certificate(self->ssl);
    result = cert == NULL ? Py_NewRef(Py_None)
        : _PySSL_CertificateFromX509(get_state_sock(self), cert, 1);
    if (peer) X509_free(cert);
    Py_END_CRITICAL_SECTION();
    return result;
}

static PyObject *
x2_tls_cipher(PySSLSocket *self, PyObject *unused)
{
    PyObject *result;
    Py_BEGIN_CRITICAL_SECTION(self);
    const SSL_CIPHER *cipher = SSL_get_current_cipher(self->ssl);
    result = cipher == NULL ? Py_NewRef(Py_None) : Py_BuildValue("(sss)",
        SSL_CIPHER_get_name(cipher), SSL_CIPHER_standard_name(cipher), SSL_CIPHER_get_version(cipher));
    Py_END_CRITICAL_SECTION();
    return result;
}

static PyObject *
x2_tls_servername(PySSLSocket *self, PyObject *unused)
{
    PyObject *result;
    Py_BEGIN_CRITICAL_SECTION(self);
    const char *name = SSL_get_servername(self->ssl, TLSEXT_NAMETYPE_host_name);
    result = name == NULL ? Py_NewRef(Py_None) : PyUnicode_FromString(name);
    Py_END_CRITICAL_SECTION();
    return result;
}

static PyObject *
x2_tls_set_servername(PySSLSocket *self, PyObject *arg)
{
    Py_ssize_t len;
    const char *name = PyUnicode_AsUTF8AndSize(arg, &len);
    if (name == NULL) return NULL;
    if (memchr(name, '\0', len) != NULL) {
        PyErr_SetString(PyExc_ValueError, "embedded null byte in server name");
        return NULL;
    }
    int ok;
    Py_BEGIN_CRITICAL_SECTION(self);
    ok = SSL_set_tlsext_host_name(self->ssl, name);
    if (ok) Py_XSETREF(self->server_hostname, Py_NewRef(arg));
    else _setSSLError(get_state_sock(self), NULL, 0, __FILE__, __LINE__);
    Py_END_CRITICAL_SECTION();
    if (!ok) return NULL;
    Py_RETURN_NONE;
}

static PyObject *
x2_tls_finished(PySSLSocket *self, PyObject *arg)
{
    int peer = PyObject_IsTrue(arg);
    if (peer < 0) return NULL;
    /* TLS Finished is at most the digest size, or 36 bytes for SSL 3. */
    unsigned char bytes[EVP_MAX_MD_SIZE];
    size_t len;
    Py_BEGIN_CRITICAL_SECTION(self);
    len = peer ? SSL_get_peer_finished(self->ssl, bytes, sizeof(bytes))
               : SSL_get_finished(self->ssl, bytes, sizeof(bytes));
    Py_END_CRITICAL_SECTION();
    if (len == 0) Py_RETURN_NONE;
    assert(len <= sizeof(bytes));
    return PyBytes_FromStringAndSize((const char *)bytes, len);
}

static PyObject *
x2_tls_export_keying_material(PySSLSocket *self, PyObject *args)
{
    Py_ssize_t len, label_len;
    const char *label;
    Py_buffer context = {0};
    if (!PyArg_ParseTuple(args, "ns#|y*:_x2_export_keying_material", &len, &label, &label_len, &context)) {
        return NULL;
    }
    PyObject *result = NULL;
    Py_BEGIN_CRITICAL_SECTION(self);
    if (len < 0 || !SSL_is_init_finished(self->ssl)) {
        PyErr_SetString(PyExc_ValueError, "Keying material requires a completed TLS handshake and non-negative length");
    } else {
        result = PyBytes_FromStringAndSize(NULL, len);
        if (result != NULL && SSL_export_keying_material(self->ssl,
                (unsigned char *)PyBytes_AS_STRING(result), len, label, label_len,
                context.buf, context.len, context.obj != NULL) != 1) {
            Py_CLEAR(result);
            _setSSLError(get_state_sock(self), NULL, 0, __FILE__, __LINE__);
        }
    }
    Py_END_CRITICAL_SECTION();
    PyBuffer_Release(&context);
    return result;
}

static PyObject *
x2_tls_session(PySSLSocket *self, PyObject *unused)
{
    PyObject *result = NULL;
    Py_BEGIN_CRITICAL_SECTION(self);
    SSL_SESSION *session = SSL_get_session(self->ssl);
    if (session == NULL) {
        result = Py_NewRef(Py_None);
    } else {
        int len = i2d_SSL_SESSION(session, NULL);
        if (len > 0) {
            result = PyBytes_FromStringAndSize(NULL, len);
            if (result != NULL) {
                unsigned char *bytes = (unsigned char *)PyBytes_AS_STRING(result);
                if (i2d_SSL_SESSION(session, &bytes) != len) Py_CLEAR(result);
            }
        }
        if (result == NULL && !PyErr_Occurred()) {
            _setSSLError(get_state_sock(self), NULL, 0, __FILE__, __LINE__);
        }
    }
    Py_END_CRITICAL_SECTION();
    return result;
}

static PyObject *
x2_tls_set_session(PySSLSocket *self, PyObject *arg)
{
    Py_buffer data;
    if (PyObject_GetBuffer(arg, &data, PyBUF_SIMPLE) < 0) return NULL;
    int ok = 0;
    Py_BEGIN_CRITICAL_SECTION(self);
    if (data.len > LONG_MAX || self->socket_type != PY_SSL_CLIENT || SSL_is_init_finished(self->ssl)) {
        PyErr_SetString(PyExc_ValueError, "A TLS session can only be set on a client before the handshake");
    } else {
        const unsigned char *bytes = data.buf;
        SSL_SESSION *session = d2i_SSL_SESSION(NULL, &bytes, (long)data.len);
        ok = session != NULL && SSL_set_session(self->ssl, session) == 1;
        SSL_SESSION_free(session);
        if (!ok) _setSSLError(get_state_sock(self), NULL, 0, __FILE__, __LINE__);
    }
    Py_END_CRITICAL_SECTION();
    PyBuffer_Release(&data);
    if (!ok) return NULL;
    Py_RETURN_NONE;
}

static PyObject *
x2_tls_ticket(PySSLSocket *self, PyObject *unused)
{
    PyObject *result;
    Py_BEGIN_CRITICAL_SECTION(self);
    const unsigned char *ticket = NULL;
    size_t len = 0;
    SSL_SESSION *session = SSL_get_session(self->ssl);
    if (session != NULL && self->socket_type == PY_SSL_CLIENT) {
        SSL_SESSION_get0_ticket(session, &ticket, &len);
    }
    result = ticket == NULL ? Py_NewRef(Py_None) : PyBytes_FromStringAndSize((const char *)ticket, len);
    Py_END_CRITICAL_SECTION();
    return result;
}

static PyObject *
x2_tls_ephemeral_key_info(PySSLSocket *self, PyObject *unused)
{
    PyObject *result = NULL;
    EVP_PKEY *key = NULL;
    Py_BEGIN_CRITICAL_SECTION(self);
    if (!SSL_get_peer_tmp_key(self->ssl, &key)) {
        result = Py_NewRef(Py_None);
    } else {
        int id = EVP_PKEY_base_id(key);
        const char *group = NULL;
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
        char name[80];
#endif
        switch (id) {
        case EVP_PKEY_DH:
        case EVP_PKEY_DHX:
            result = Py_BuildValue("(sis)", "DH", EVP_PKEY_bits(key), NULL);
            break;
        case EVP_PKEY_EC:
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
            if (EVP_PKEY_get_group_name(key, name, sizeof(name), NULL)) group = name;
#else
            group = OBJ_nid2sn(EC_GROUP_get_curve_name(EC_KEY_get0_group(EVP_PKEY_get0_EC_KEY(key))));
#endif
            result = Py_BuildValue("(sis)", "ECDH", EVP_PKEY_bits(key), group);
            break;
        case EVP_PKEY_X25519:
        case EVP_PKEY_X448:
            result = Py_BuildValue("(sis)", "ECDH", EVP_PKEY_bits(key), OBJ_nid2sn(id));
            break;
        default:
            result = Py_NewRef(Py_None);
            break;
        }
        EVP_PKEY_free(key);
    }
    Py_END_CRITICAL_SECTION();
    return result;
}

static const char *
x2_tls_signature_name(int signature)
{
    switch (signature) {
    case NID_rsaEncryption: return "RSA";
    case NID_rsassaPss: return "RSA-PSS";
    case NID_dsa: return "DSA";
    case NID_X9_62_id_ecPublicKey: return "ECDSA";
    case NID_ED25519: return "Ed25519";
    case NID_ED448: return "Ed448";
    default:
        return OBJ_nid2sn(signature);
    }
}

static PyObject *
x2_tls_shared_sigalgs(PySSLSocket *self, PyObject *unused)
{
    PyObject *result;
    Py_BEGIN_CRITICAL_SECTION(self);
    int len = SSL_get_shared_sigalgs(self->ssl, 0, NULL, NULL, NULL, NULL, NULL);
    result = PyList_New(len);
    if (result != NULL) {
        for (int i = 0; i < len; i++) {
            int signature, hash;
            SSL_get_shared_sigalgs(self->ssl, i, &signature, &hash, NULL, NULL, NULL);
            const char *sign_name = x2_tls_signature_name(signature);
            const char *hash_name = OBJ_nid2sn(hash);
            PyObject *name = PyUnicode_FromFormat("%s+%s",
                sign_name == NULL ? "UNDEF" : sign_name, hash_name == NULL ? "UNDEF" : hash_name);
            if (name == NULL) {
                Py_CLEAR(result);
                break;
            }
            PyList_SET_ITEM(result, i, name);
        }
    }
    Py_END_CRITICAL_SECTION();
    return result;
}

static PyObject *
x2_tls_set_max_send_fragment(PySSLSocket *self, PyObject *arg)
{
    long size = PyLong_AsLong(arg);
    if (size == -1 && PyErr_Occurred()) return NULL;
    int ok;
    Py_BEGIN_CRITICAL_SECTION(self);
    ok = SSL_set_max_send_fragment(self->ssl, size);
    Py_END_CRITICAL_SECTION();
    return PyBool_FromLong(ok);
}

static int
x2_tls_verify_chain(int ok, X509_STORE_CTX *store)
{
    return ok;
}

static int
x2_tls_allow_untrusted(int ok, X509_STORE_CTX *store)
{
    return 1;
}

static PyObject *
x2_tls_set_verify_mode(PySSLSocket *self, PyObject *args)
{
    int request_cert, reject_unauthorized;
    if (!PyArg_ParseTuple(args, "pp:_x2_set_verify_mode", &request_cert, &reject_unauthorized)) return NULL;
    int mode = SSL_VERIFY_NONE;
    if (self->socket_type == PY_SSL_CLIENT) {
        if (reject_unauthorized) mode = SSL_VERIFY_PEER;
    } else if (request_cert) {
        mode = SSL_VERIFY_PEER;
        if (reject_unauthorized) mode |= SSL_VERIFY_FAIL_IF_NO_PEER_CERT;
    }
    Py_BEGIN_CRITICAL_SECTION(self);
    SSL_set_verify(self->ssl, mode, reject_unauthorized ? x2_tls_verify_chain : x2_tls_allow_untrusted);
    Py_END_CRITICAL_SECTION();
    Py_RETURN_NONE;
}

static PyObject *
x2_tls_set_key_cert(PySSLSocket *self, PyObject *arg)
{
    if (!PyObject_TypeCheck(arg, get_state_sock(self)->PySSLContext_Type)) {
        PyErr_SetString(PyExc_TypeError, "Expected an SSLContext");
        return NULL;
    }
    PySSLContext *context = PySSLContext_CAST(arg);
    int ok;
    Py_BEGIN_CRITICAL_SECTION2(self, context);
    X509 *cert = SSL_CTX_get0_certificate(context->ctx);
    EVP_PKEY *key = SSL_CTX_get0_privatekey(context->ctx);
    STACK_OF(X509) *chain = NULL;
    SSL_CTX_get0_chain_certs(context->ctx, &chain);
    ok = cert != NULL && key != NULL && SSL_use_cert_and_key(self->ssl, cert, key, chain, 1) == 1;
    if (!ok) {
        if (cert == NULL || key == NULL) {
            PyErr_SetString(PyExc_ValueError, "An SSLContext with a certificate and private key is required");
        } else {
            _setSSLError(get_state_sock(self), NULL, 0, __FILE__, __LINE__);
        }
    }
    Py_END_CRITICAL_SECTION2();
    if (!ok) return NULL;
    Py_RETURN_NONE;
}

static PyObject *
x2_tls_disable_renegotiation(PySSLSocket *self, PyObject *unused)
{
    Py_BEGIN_CRITICAL_SECTION(self);
    SSL_set_options(self->ssl, SSL_OP_NO_RENEGOTIATION);
    Py_END_CRITICAL_SECTION();
    Py_RETURN_NONE;
}

static PyObject *
x2_tls_renegotiate(PySSLSocket *self, PyObject *unused)
{
    int ok;
    Py_BEGIN_CRITICAL_SECTION(self);
    ok = SSL_renegotiate(self->ssl);
    if (!ok) _setSSLError(get_state_sock(self), NULL, 0, __FILE__, __LINE__);
    Py_END_CRITICAL_SECTION();
    if (!ok) return NULL;
    Py_RETURN_NONE;
}

static PyObject *
x2_tls_context_options(PySSLContext *self, PyObject *args)
{
    unsigned long long options;
    int low_memory, check_crl;
    if (!PyArg_ParseTuple(args, "Kpp:_x2_context_options", &options, &low_memory, &check_crl)) return NULL;
    int ok;
    Py_BEGIN_CRITICAL_SECTION(self);
    if (options != 0) SSL_CTX_set_options(self->ctx, options);
    if (low_memory) SSL_CTX_set_mode(self->ctx, SSL_MODE_RELEASE_BUFFERS);
    ok = !check_crl || X509_VERIFY_PARAM_set_flags(SSL_CTX_get0_param(self->ctx), X509_V_FLAG_CRL_CHECK);
    if (!ok) _setSSLError(get_state_ctx(self), NULL, 0, __FILE__, __LINE__);
    Py_END_CRITICAL_SECTION();
    if (!ok) return NULL;
    Py_RETURN_NONE;
}

#define X2_TLS_METHODS \
    {"_x2_certificate", (PyCFunction)x2_tls_certificate, METH_O, NULL}, \
    {"_x2_cipher", (PyCFunction)x2_tls_cipher, METH_NOARGS, NULL}, \
    {"_x2_servername", (PyCFunction)x2_tls_servername, METH_NOARGS, NULL}, \
    {"_x2_set_servername", (PyCFunction)x2_tls_set_servername, METH_O, NULL}, \
    {"_x2_finished", (PyCFunction)x2_tls_finished, METH_O, NULL}, \
    {"_x2_export_keying_material", (PyCFunction)x2_tls_export_keying_material, METH_VARARGS, NULL}, \
    {"_x2_session", (PyCFunction)x2_tls_session, METH_NOARGS, NULL}, \
    {"_x2_set_session", (PyCFunction)x2_tls_set_session, METH_O, NULL}, \
    {"_x2_ticket", (PyCFunction)x2_tls_ticket, METH_NOARGS, NULL}, \
    {"_x2_ephemeral_key_info", (PyCFunction)x2_tls_ephemeral_key_info, METH_NOARGS, NULL}, \
    {"_x2_shared_sigalgs", (PyCFunction)x2_tls_shared_sigalgs, METH_NOARGS, NULL}, \
    {"_x2_set_max_send_fragment", (PyCFunction)x2_tls_set_max_send_fragment, METH_O, NULL}, \
    {"_x2_set_verify_mode", (PyCFunction)x2_tls_set_verify_mode, METH_VARARGS, NULL}, \
    {"_x2_set_key_cert", (PyCFunction)x2_tls_set_key_cert, METH_O, NULL}, \
    {"_x2_disable_renegotiation", (PyCFunction)x2_tls_disable_renegotiation, METH_NOARGS, NULL}, \
    {"_x2_renegotiate", (PyCFunction)x2_tls_renegotiate, METH_NOARGS, NULL},
