# Contribuir a Vaimaca CLI

¡Gracias por tu interés en contribuir a **Vaimaca CLI**!

## Requisitos de desarrollo

- Rust estable (`rustup`) + compilador C (`gcc` o `clang`)
- `git` 2.30+ (para soporte completo de `git worktree`)

## Flujo de verificación local

Antes de abrir un Pull Request, asegúrate de que pasen estos tres comandos sin advertencias:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Todos los tests de integración y E2E usan `MockAdapter` y repositorios Git temporales, por lo que **no consumen tokens ni cuota real** de tus suscripciones.

## Agregar un nuevo proveedor o adaptador

Consulta la guía detallada en [docs/adapters.md](docs/adapters.md).

## Protocolo para nuevas interfaces (Tauri, Web UI, VS Code)

Consulta [docs/rpc-protocol.md](docs/rpc-protocol.md) para conectarte a `vaimaca daemon start` vía `POST /rpc`, `GET /ws` y `POST /mcp`.

## Licencia

Al contribuir aceptas que tus cambios se publiquen bajo licencia dual **MIT OR Apache-2.0**.
