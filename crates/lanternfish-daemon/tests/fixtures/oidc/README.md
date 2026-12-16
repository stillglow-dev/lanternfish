TEST-ONLY key material for the OIDC tests. Never use outside tests.

- `rsa-a.pk8`, `rsa-b.pk8`: RSA-2048 PKCS#8 DER signing keys (`openssl genpkey` + `openssl pkcs8 -topk8 -nocrypt -outform DER`).
- `rsa-1024.jwk.json`: the public JWK of an RSA-1024 key (private key discarded), only to test the size refusal.
- `tls/ca.pem`: a test CA (P-256, 100-year validity, `ca.cnf`); its private key was discarded.
- `tls/server.crt.der`, `tls/server.key.der`: a leaf for `127.0.0.1`/`localhost` signed by that CA (`tls/leaf.cnf`, `serverAuth`).
