# Vendored tinyasr

Upstream: `dkaraush/tinyasr` at `c2e03f26442ab2e4b9e14c3919a85eede2f86d84`
(Apache-2.0, see `LICENSE`). `src/` is an unmodified copy; `Cargo.toml` is
reduced to what the app builds.

It is copied here rather than taken from crates.io or Git because the published
0.1.0 is older and still licensed under the GPL, and the Git repository carries
over 1 GB of model packs that Cargo would clone.

`models/` holds the two small helper models every language pack needs, from
`TelegramMessenger/TinyASR` on Hugging Face at
`0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239`:

- `silero_vad.onnx.gz`: Silero VAD (MIT, https://github.com/snakers4/silero-vad)
- `tinylid.bin.gz`: spoken language identification (Apache-2.0)

The language packs themselves are downloaded by the app
(`src/backend/native/models.rs`).
