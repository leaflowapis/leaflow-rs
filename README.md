# leaflow-rs

Rust SDK for the Leaflow platform, generated from the [leaflowapis](https://github.com/leaflowapis/leaflowapis) contracts.
Each service is a crate named `leaflow-<service>`.

| feature | contents |
| --- | --- |
| `rest` | models and async client for the OpenAPI contract |
| `rustls` | HTTPS access through reqwest |
| `proto` | protobuf messages and service paths |

All features are enabled by default.

```rust
let provider = leaflow_auth::TokenProvider::from_env()?;
let token = provider.token().await?;
let client = leaflow_fleet::v1::HttpClient::new().with_api_key(token);
let machines = client.list_machines(None, None, None::<&str>).await?;
```

`leaflow-auth` loads service account credentials from `LEAFLOW_CREDENTIALS` (file path, inline JSON, or Base64 JSON), `LEAFLOW_CREDENTIALS_BASE64`, split `LEAFLOW_SERVICE_ACCOUNT_*` env vars, or `Credentials::from_parts(...)`, caches exchanged tokens, and refreshes automatically before expiry.

## Generation

```sh
npm ci
python3 scripts/generate.py
```

The contract version is recorded in `CONTRACTS_REF`. `CONTRACTS_DIR` may point to a clean checkout at that ref.
