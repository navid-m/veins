/* OpenSSL-backed primitives for veins: Ed25519, TLS 1.3, and TCP connect. */

#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <stdio.h>

#include <openssl/evp.h>
#include <openssl/ssl.h>
#include <openssl/err.h>
#include <openssl/x509.h>

#include <sys/types.h>
#include <sys/socket.h>
#include <netdb.h>
#include <unistd.h>
#include <sys/stat.h>

int vn_ed25519_public_from_seed(const unsigned char *seed, unsigned char *pub) {
    EVP_PKEY *pkey = EVP_PKEY_new_raw_private_key(EVP_PKEY_ED25519, NULL, seed, 32);
    if (!pkey) return 0;
    size_t len = 32;
    int ok = EVP_PKEY_get_raw_public_key(pkey, pub, &len);
    EVP_PKEY_free(pkey);
    return ok == 1 && len == 32;
}

int vn_ed25519_sign(const unsigned char *seed, const unsigned char *msg,
                    size_t msg_len, unsigned char *sig) {
    EVP_PKEY *pkey = EVP_PKEY_new_raw_private_key(EVP_PKEY_ED25519, NULL, seed, 32);
    if (!pkey) return 0;
    EVP_MD_CTX *ctx = EVP_MD_CTX_new();
    if (!ctx) { EVP_PKEY_free(pkey); return 0; }
    int ok = 0;
    size_t sig_len = 64;
    if (EVP_DigestSignInit(ctx, NULL, NULL, NULL, pkey) == 1) {
        if (EVP_DigestSign(ctx, sig, &sig_len, msg, msg_len) == 1 && sig_len == 64) ok = 1;
    }
    EVP_MD_CTX_free(ctx);
    EVP_PKEY_free(pkey);
    return ok;
}

int vn_ed25519_verify(const unsigned char *pub, const unsigned char *msg,
                      size_t msg_len, const unsigned char *sig) {
    EVP_PKEY *pkey = EVP_PKEY_new_raw_public_key(EVP_PKEY_ED25519, NULL, pub, 32);
    if (!pkey) return 0;
    EVP_MD_CTX *ctx = EVP_MD_CTX_new();
    if (!ctx) { EVP_PKEY_free(pkey); return 0; }
    int ok = 0;
    if (EVP_DigestVerifyInit(ctx, NULL, NULL, NULL, pkey) == 1) {
        if (EVP_DigestVerify(ctx, sig, 64, msg, msg_len) == 1) ok = 1;
    }
    EVP_MD_CTX_free(ctx);
    EVP_PKEY_free(pkey);
    return ok;
}

static void vn_ssl_error(char *err, size_t cap) {
    if (!err || cap == 0) {
        ERR_clear_error();
        return;
    }
    unsigned long code = ERR_get_error();
    if (code == 0) {
        if (cap > 0) err[0] = 0;
        return;
    }
    ERR_error_string_n(code, err, cap);
}

void *vn_tls_server_ctx(const char *cert, const char *key) {
    SSL_CTX *ctx = SSL_CTX_new(TLS_server_method());
    if (!ctx) return NULL;
    if (SSL_CTX_set_min_proto_version(ctx, TLS1_3_VERSION) != 1) goto fail;
    if (SSL_CTX_use_certificate_chain_file(ctx, cert) != 1) goto fail;
    if (SSL_CTX_use_PrivateKey_file(ctx, key, SSL_FILETYPE_PEM) != 1) goto fail;
    if (SSL_CTX_check_private_key(ctx) != 1) goto fail;
    return ctx;
fail:
    SSL_CTX_free(ctx);
    return NULL;
}

void *vn_tls_client_ctx(void) {
    SSL_CTX *ctx = SSL_CTX_new(TLS_client_method());
    if (!ctx) return NULL;
    if (SSL_CTX_set_min_proto_version(ctx, TLS1_3_VERSION) != 1) {
        SSL_CTX_free(ctx);
        return NULL;
    }
    SSL_CTX_set_verify(ctx, SSL_VERIFY_PEER, NULL);
    if (SSL_CTX_set_default_verify_paths(ctx) != 1) {
        SSL_CTX_free(ctx);
        return NULL;
    }
    return ctx;
}

void *vn_tls_client_ctx_pinned(void) {
    SSL_CTX *ctx = SSL_CTX_new(TLS_client_method());
    if (!ctx) return NULL;
    if (SSL_CTX_set_min_proto_version(ctx, TLS1_3_VERSION) != 1) {
        SSL_CTX_free(ctx);
        return NULL;
    }
    SSL_CTX_set_verify(ctx, SSL_VERIFY_NONE, NULL);
    return ctx;
}

void *vn_tls_accept(void *ctx, int fd, char *err, size_t err_cap) {
    SSL *ssl = SSL_new((SSL_CTX *)ctx);
    if (!ssl) { vn_ssl_error(err, err_cap); return NULL; }
    SSL_set_fd(ssl, fd);
    if (SSL_accept(ssl) != 1) {
        vn_ssl_error(err, err_cap);
        SSL_free(ssl);
        return NULL;
    }
    return ssl;
}

void *vn_tls_connect(void *ctx, int fd, const char *host, char *err, size_t err_cap) {
    SSL *ssl = SSL_new((SSL_CTX *)ctx);
    if (!ssl) { vn_ssl_error(err, err_cap); return NULL; }
    SSL_set_fd(ssl, fd);
    if (host && host[0]) {
        SSL_set_tlsext_host_name(ssl, host);
        SSL_set1_host(ssl, host);
    }
    if (SSL_connect(ssl) != 1) {
        vn_ssl_error(err, err_cap);
        SSL_free(ssl);
        return NULL;
    }
    return ssl;
}

long vn_tls_read(void *ssl, void *buf, size_t len) {
    int n = SSL_read((SSL *)ssl, buf, (int)len);
    if (n <= 0) return -1;
    return n;
}

long vn_tls_write(void *ssl, const void *buf, size_t len) {
    int n = SSL_write((SSL *)ssl, buf, (int)len);
    if (n <= 0) return -1;
    return n;
}

int vn_tls_exporter(void *ssl, unsigned char *out, size_t len) {
    static const char label[] = "EXPORTER-veins-auth/1";
    return SSL_export_keying_material((SSL *)ssl, out, len, label,
                                      sizeof(label) - 1, NULL, 0, 0) == 1;
}

int vn_tls_peer_sha256(void *ssl, unsigned char out[32]) {
    X509 *cert = SSL_get1_peer_certificate((SSL *)ssl);
    if (!cert) return 0;
    unsigned int len = 0;
    int ok = X509_digest(cert, EVP_sha256(), out, &len) == 1 && len == 32;
    X509_free(cert);
    return ok;
}

void vn_tls_free(void *ssl) {
    if (!ssl) return;
    SSL_shutdown((SSL *)ssl);
    SSL_free((SSL *)ssl);
}

void vn_tls_ctx_free(void *ctx) {
    if (ctx) SSL_CTX_free((SSL_CTX *)ctx);
}

int vn_tcp_connect(const char *host, int port) {
    struct addrinfo hints;
    struct addrinfo *res = NULL;
    char service[16];
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    snprintf(service, sizeof(service), "%d", port);
    if (getaddrinfo(host, service, &hints, &res) != 0) return -1;
    int fd = -1;
    for (struct addrinfo *it = res; it != NULL; it = it->ai_next) {
        fd = socket(it->ai_family, it->ai_socktype, it->ai_protocol);
        if (fd < 0) continue;
        if (connect(fd, it->ai_addr, it->ai_addrlen) == 0) break;
        close(fd);
        fd = -1;
    }
    freeaddrinfo(res);
    return fd;
}

int vn_file_mode(const char *path) {
    struct stat st;
    if (stat(path, &st) != 0) return -1;
    return (int)(st.st_mode & 07777);
}

int vn_chmod(const char *path, int mode) {
    return chmod(path, (mode_t)mode);
}
