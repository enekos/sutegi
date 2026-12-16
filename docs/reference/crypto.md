# Crypto primitives

`sutegi::crypto` is part of the core. It supplies hashing, HMAC, PBKDF2, HKDF,
authenticated encryption, OS randomness and encoding helpers.

```rust
use sutegi::crypto;

fn main() -> Result<(), String> {
    // This example uses a temporary key. Keep a persistent master key in a secret store.
    let master = crypto::random_bytes(32)?;
    let key: [u8; 32] = crypto::hkdf_sha256(&master, b"", b"example:enc", 32)
        .try_into().expect("requested 32 bytes");
    let sealed = crypto::seal(&key, b"secret")?;
    assert_eq!(crypto::open(&key, &sealed).as_deref(), Some(&b"secret"[..]));

    let mac_key = crypto::hkdf_sha256(&master, b"", b"example:mac", 32);
    let mac = crypto::hmac_sha256(&mac_key, b"message");
    assert_eq!(mac.len(), 32);
    Ok(())
}
```

## Choosing a nonce policy

ChaCha20-Poly1305 requires a unique nonce for every encryption under one key
([RFC 8439, sections 2.8 and 4](https://www.rfc-editor.org/rfc/rfc8439#section-4)).
`seal` samples 96 bits from the OS and returns the nonce, ciphertext and 16-byte
tag in that order. It returns an error if the OS cannot provide randomness.
`open` authenticates the ciphertext before decryption.

Random sampling does not enforce the RFC uniqueness requirement. For *n* independent uniform draws the probability
of any collision is at most `n(n − 1) / 2^97`. Count all writers that share
a key, including replicas and previous process lifetimes. Choose a per-key
usage limit and rotate before reaching it. The library has no shared counter
or automatic key rotation.

For deterministic uniqueness, use `chacha20_poly1305_seal` with an explicit
nonce and a durable allocator. Allocate disjoint ranges to writers and
rotate the key if a restore could roll the allocator back. Use separate
HKDF labels for separate purposes.

## Timing assurance

`constant_time_eq` checks the public lengths first and accumulates the XOR
differences over equal-length slices. The final `black_box` is a best-effort
hint. [Rust provides no cryptographic timing guarantee](https://doc.rust-lang.org/std/hint/fn.black_box.html).
Review optimized code and measure each supported release target when changing
the compiler, build flags or comparison code. Functional tests and RFC
vectors verify outputs only.

See [production readiness](honesty.md) for the scope of testing and the
outstanding independent review.
