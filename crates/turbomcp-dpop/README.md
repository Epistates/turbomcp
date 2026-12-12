# TurboMCP DPoP

RFC 9449 compliant DPoP (Demonstrating Proof-of-Possession) implementation for OAuth 2.0.

## Storage and device requirements

The `hsm-yubico` feature uses yubihsm2 for HTTP, HTTPS and USB connectors.
Existing object labels remain discoverable. New labels use the device's
40-byte limit and contain a UUID without hyphens.

The `redis-storage` feature uses Fred. Select the topology and encryption
with the connection URL.

| Deployment | Example |
| --- | --- |
| Standalone | `redis://localhost:6379/0` |
| Standalone with TLS | `rediss://redis.example.org:6380/0` |
| Cluster | `redis-cluster://localhost:7000?node=localhost:7001` |
| Cluster with TLS | `rediss-cluster://a.example.org:6380?node=b.example.org:6380` |

Use TLS outside trusted local connections. The client uses native trust roots
and checks server identities. Cluster nodes must advertise reachable addresses
covered by their certificates. Use database zero in cluster mode.

Allow PING, SCAN, EXISTS, EVAL and PSETEX on the storage namespace and cluster
discovery commands for clustered deployments. Fred also performs connection
setup. Keep the clock and expiration policy consistent across nodes.

Standalone keys retain the v3 format. Cluster keys use a SHA-256 hash of the
client ID in a Redis hash tag, keeping both records in one slot. Custom cluster
prefixes cannot contain braces. Changing topology creates a separate replay
namespace. Drain requests and wait out the maximum accepted proof lifetime and
stored replay TTL before switching. Do not split traffic between namespaces.

Run `bash .github/ci/redis.sh` from the workspace root after the workspace
tests have built the test binaries. The fixture requires TLS-enabled Redis
server and CLI binaries, OpenSSL and available local ports 16379–16380,
17001–17003, 18001–18003 and the corresponding cluster bus ports.

## Features

- **RFC 9449 Compliance** - Full specification implementation
- **Cryptographic Security** - ES256 (ECDSA P-256) only for maximum security
- **Token Binding** - Prevents stolen token usage
- **Replay Protection** - Nonce tracking and timestamp validation
- **HSM Support** - PKCS#11 and YubiHSM integration
- **Redis Storage** - Distributed nonce tracking

## Algorithm Choice: ES256 Only

**TurboMCP DPoP exclusively supports ES256 (ECDSA P-256)** as of v2.2.0+. This is an intentional security decision, not a limitation.

### Why ES256 Only?

| Criterion | ES256 (ECDSA P-256) | RSA (RS256/PS256) |
|:----------|:--------------------|:------------------|
| **Security** | Timing-attack resistant | Vulnerable (RUSTSEC-2023-0071) |
| **Key Size** | 256 bits | 2048-4096 bits |
| **Signature Size** | 64 bytes | 256-512 bytes |
| **Performance** | Faster signing/verification | Slower operations |
| **2026 Compliance** | Recommended by NIST | Being phased out |

### Security Advisory

RSA algorithm support was removed due to **RUSTSEC-2023-0071**, which affects the `rsa` crate's PKCS#1 v1.5 padding implementation. The vulnerability allows timing side-channel attacks that can leak private key information.

**Q1 2026 Best Practices** recommend:
- ES256 (P-256) for new implementations
- ES384 (P-384) for higher security requirements
- Avoiding RSA for new DPoP/JWT signing implementations

### Migration from RSA

If you're migrating from an RSA-based DPoP implementation:

1. **Generate new ES256 keys**: Existing RSA keys cannot be converted
2. **Update client configurations**: Point to new JWKS endpoint
3. **Rotate during maintenance window**: Old tokens remain valid until expiry
4. **Update JWKS endpoints**: Serve only ES256 public keys

```rust
use turbomcp_dpop::DpopKeyPair;
use turbomcp_dpop::helpers::public_key_to_jwk;

// Generate new ES256 key pair
let key_pair = DpopKeyPair::generate_p256()?;

// Export public key as a JWK (for JWKS endpoints)
let jwk = public_key_to_jwk(&key_pair.public_key)?;
```

### References

- [RFC 9449: DPoP](https://www.rfc-editor.org/rfc/rfc9449.html)
- [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071.html)
- [NIST SP 800-186: Recommendations for Discrete Logarithm-based Cryptography](https://csrc.nist.gov/publications/detail/sp/800-186/final)

## Usage

```toml
[dependencies]
turbomcp-dpop = "3.8.0-rc.1"

# With Redis storage
turbomcp-dpop = { version = "3.8.0-rc.1", features = ["redis-storage"] }

# With HSM support
turbomcp-dpop = { version = "3.8.0-rc.1", features = ["hsm"] }
```

## Feature Flags

- `default` - Core DPoP functionality
- `redis-storage` - Redis backend for nonce tracking
- `hsm-pkcs11` - PKCS#11 HSM support
- `hsm-yubico` - YubiHSM support
- `hsm` - All HSM backends
- `test-utils` - Test utilities

## License

MIT
