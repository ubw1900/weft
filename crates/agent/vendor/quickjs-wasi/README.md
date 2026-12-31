# QuickJS WebAssembly runtime

`quickjs.wasm` is the unmodified `package/quickjs.wasm` from the [`quickjs-wasi` 3.6.2 release](https://registry.npmjs.org/quickjs-wasi/-/quickjs-wasi-3.6.2.tgz), built from [quickjs-wasi 5a7a0ee](https://github.com/vercel-labs/quickjs-wasi/tree/5a7a0eeda87c99542f8cf3095b6d61ecfa755977) and [QuickJS-NG 0.17.0](https://github.com/quickjs-ng/quickjs/tree/v0.17.0) with WASI SDK 32. Zed does not ship the npm JavaScript wrapper or optional extensions.

- Release integrity (SHA-512, base64): `FCqGtGOrMgzUiIrMNMA2YnsOxCNwo31dzqXvclXUC6xeT35NJLKXQJsvbeCTjvoFAwZgEAPg8U6+KAPDGXn8Mg==`
- Artifact SHA-256: `d4c9375f2b1ca4dc95f72c8aa2982a7a9951ac8011490d79c6582df732b4bbd9`

To update, verify the npm release integrity before extracting `package/quickjs.wasm`; review upstream release notes and security advisories, update the notices, and run the Code Mode Wasm tests against the new module.
