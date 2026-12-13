# LightGo

An engine with good network code and RT: a 3D engine for online shooters, written in Rust on Vulkan with hardware ray tracing.

Status: early development (milestone 2: a ray traced triangle).

```sh
cargo run -p client
```

Requirements: Rust 1.85+, a Vulkan 1.3 GPU with ray tracing (RTX 20+, RX 6000+, Arc), the
Vulkan validation layers and `glslc` for shader development.
