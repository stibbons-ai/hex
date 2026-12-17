# V1 composes its services explicitly in the Server crate, without Shaku

[#76](https://github.com/stibbons-ai/hex/issues/76) requires every service dependency to be a trait, borrowed by default, boxed for exclusive ownership and behind `Arc` only where it is really shared, and forbids dependency injection from imposing `'static`, `Send` or `Sync`. The spike [#79](https://github.com/stibbons-ai/hex/issues/79) ([`spikes/composition`](../../spikes/composition/README.md)) runs one Filing use case, resolving a Filing month from an extracted Document date, under two composition roots: plain constructors and Shaku 0.6.4. Domain and Application are the same crate in both, and that crate depends on std only. Shaku can hold only `'static` components behind `Arc` that are `Send + Sync`, plus `'static` services it creates on each call. Explicit composition holds every ownership shape the rules ask for, so V1's Server crate wires services with plain constructors and uses no DI container. Where the ownership rules and a container's convenience conflict, the rules win.

## Evidence

The spike's `ResolveFilingMonth<'a>` borrows `&'a dyn DateExtractor` and owns `Box<dyn FallbackLog + 'a>` exclusively. Before any synchronous use, both roots await an asynchronous startup: a local settings file, read on a helper thread, that sets the UTC offset for the received-date fallback. Both roots give identical output with the production-shaped adapters. Both give the same, different output with the test replacements. Both stop at startup when the settings are missing or invalid. The tests that prove this are in `roots/tests/roots.rs` and `roots/tests/cli.rs`.

Each probe feature in `probes/` changes one line, turning a control that compiles into the rejected variant. `probes/tests/compile.rs` checks that every error carries the expected code and message and points at the probe.

| Case | Explicit root | Shaku 0.6.4 root (default `thread_safe` feature) |
| --- | --- | --- |
| Borrowed, non-`'static` test adapter (`FixtureDates<'a>` over a table on the stack) | Passed by reference | Registering it fails with `E0597`: `table` does not live long enough. The control compiles only after leaking the table to `'static`. The spike instead copies the table into an owned `OwnedFixtureDates`. |
| Exclusive, mutable service (`FallbackLog::record(&mut self)`) | `Box` owned by the use case; the test log borrows `&mut Vec` | Components are handed out only as `&` or `Arc`. Calling `record` fails with `E0596`, and `Arc::get_mut` on a resolved component returns `None` at runtime. The closest route is a provider, which returns a fresh `Box` on each call. |
| Provided service that borrows the caller's state | Not needed | A provider override must be `'static`. Capturing a borrow fails with `E0597`: `sink` does not live long enough. The spike's replacement shares `Arc<Mutex<Vec<String>>>` with the test instead. |
| Single-threaded adapter (holds an `Rc`) | The use case accepts it (compiled in the probe crate) | Registering it fails with `E0277`: `Rc<str>` cannot be sent or shared between threads safely. |
| The Application port as component interface | Not applicable | `dyn DateExtractor + Send + Sync` fails with `E0277`: it does not implement `Interface`, because `Interface` is a blanket alias over sized `Any + Send + Sync` types. Shaku resolves only trait objects of a named subtrait of `shaku::Interface`. The spike keeps that bound out of Application with a root-side `DateExtractorComponent: DateExtractor + Interface` and upcasts to `&dyn DateExtractor`. |
| Shared by several owners (one worker thread per Document; the root returns the started workers and the caller joins them after the root has returned) | `Arc<dyn DateExtractor + Send + Sync>`, one clone per worker, because each worker outlives the composing call. The threads impose `Send + Sync`, not composition. | Equivalent: the workers share the module through `Arc`. Each worker asks the provider for its own log inside the thread because the root chose `dyn FallbackLog` without `Send` as the provided interface; `Provider::Interface` has no `Send` bound, and a root naming `dyn FallbackLog + Send` can move a provided log into a worker (scratch check). The provider's own costs are that the log must be `'static` (`borrowed_provider` probe) and is created on every request. |
| Asynchronous startup | Awaited, then passed to constructors; a missing argument is a compile error | Awaited before the synchronous `build()` and passed in as component parameters. A derived component's field without a `#[shaku(default)]` attribute has no default: a root that omits the parameters panics in `build()` at runtime (`roots/tests/roots.rs`). Only fields marked `#[shaku(default)]`, or hand-written `Parameters`, fall back silently to their `Default` (`module_build_context.rs:118`, `unwrap_or_default`). Component `build` cannot fail, so fallible startup has to happen before the container is built. |

Inside the use case, Shaku is harmless. The Shaku root resolves `&dyn DateExtractorComponent` and calls the same borrowing use case, so the container's restrictions apply only to what it holds, not to the code that calls Application. The costs all sit at registration: every borrowed or exclusive service has to become an owned `'static` copy, an `Arc<Mutex<_>>`, a leak or a provider; every interface needs a root-side subtrait; and required startup data becomes a runtime panic instead of a compile error. Across the comparison, Shaku added no capability that explicit composition lacks.

Reproduce from `spikes/composition` with Rust 1.100.1 (`rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1 (3acc79c0c 2026-11-05)`), locked to shaku 0.6.4, shaku_derive 0.6.4, anymap3 1.1.0, syn 3.0.10, quote 1.0.47, proc-macro2 1.0.107 and unicode-ident 1.0.27:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo run --locked -- shaku fixtures/utc-plus-1.toml /tmp/fallback.log \
  fixtures/invoice.txt@1796081400 fixtures/undated.txt@1796081400 \
  fixtures/impossible-date.txt@1796081400 fixtures/scan.bin@1796081400
cargo check --package composition-spike-probes --features borrowed_component   # fails by design: one rejection
```

## Considered Options

- Shaku with its default `thread_safe` feature: rejected because of the rejections above.
- Shaku without `thread_safe`: this removes `Send + Sync`, but `Interface = Any`, and component storage still require `'static`, and components are still shared (`shaku-0.6.4/src/component.rs`). Read from source; not probed.
- Shaku for genuinely shared services only, explicit constructors for the rest: two conventions for one job, and the shared case already takes one `Arc` and one line without a container.
- Shaku providers for every exclusive service: a fresh `'static` `Box` per call, with no borrowed state. Whether it is `Send` is the root's choice of provided interface, not a Shaku limit.
- No other DI container was evaluated. Composition through generic parameters (`ResolveFilingMonth<D: DateExtractor>`) was not compared; trait objects follow #76.

## Consequences

- The Server crate constructs adapters and use cases in plain Rust and owns the choice of borrow, `Box` or `Arc` for each dependency. Domain, Application and Adapters carry no DI attributes, traits or bounds.
- Wiring is ordinary code: a missing dependency is a compile error, and the wiring can't be resolved or overridden at runtime. Tests replace adapters by constructing the use case with other implementations, as the spike's tests do.
- An `Arc` needs its own justification at the root, such as a thread or task that outlives the composing frame; the spike's roots hand their running workers to the caller for that reason. A root that keeps all its work inside its lexical scope (`thread::scope`) borrows instead and does not use `Arc` just for concurrency.
- No production dependency is added. The spike's Shaku dependency stays in `spikes/composition`, which is not production code; its licences are in [THIRD_PARTY_NOTICES](../../THIRD_PARTY_NOTICES).
- The async runtime remains open. The spike's park/unpark `block_on` only proves that startup is awaited before synchronous use.
- Revisit if Server wiring grows past what one reader can follow, if a Shaku release (or another container) supports non-`'static` or exclusively owned services without `Send + Sync`, or if the chosen async runtime makes `'static + Send + Sync` services the norm anyway.
