# `IconcExample`

Minimal example font demonstrating `iconc` with the Apache-2.0 `home` icon
(`U+E88A`, ligature `home`) smoothly animating across `FILL` (`0` → `1`) via
interpolatable masters, plus an `rclt` auto-variation rule swapping `home` →
`home.fill` at `FILL >= 0.99`.

## Build

```bash
cargo run --release -- example/iconc_example.json -o example/build
```

This outputs `example/build/IconcExample[FILL].ttf`.
