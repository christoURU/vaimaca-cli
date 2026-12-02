# Guía de Adaptadores — Vaimaca CLI

Vaimaca CLI usa un contrato único (`AgentAdapter`) para orquestar CLIs oficiales de suscripciones, agentes ACP, comandos personalizados y APIs HTTP/locales sin acoplar el motor (`vaimaca-core`) a ningún proveedor.

## Cómo agregar un nuevo proveedor

1. **Declarar el `ProviderKind`** en `crates/vaimaca-protocol/src/provider.rs`.
2. **Registrar metadatos en el catálogo** en `crates/vaimaca-adapters/src/catalog.rs`:
   - `default_binary` (si es CLI) o `default_base_url` / `default_api_key_env` (si es API).
   - `profile_isolation_env` (ej. `CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME`, `CODEX_HOME`, `ATOMIC_AGENT_STATE_DIR`).
   - `capabilities` (ventana de contexto, `stream-json`, `acp`, `mcp`, herramientas nativas).
3. **Configurar flags headless** en `GenericCliAdapter::build_args` (`crates/vaimaca-adapters/src/cli.rs`), o implementar un adaptador dedicado si el proveedor usa un protocolo propio.
4. **Añadir patrones de error de cuota** en `crates/vaimaca-adapters/src/error_parser.rs` con un test unitario que cubra los mensajes reales de rate-limit o auth expirada del proveedor.
5. **Agregar un bloque comentado** en `vaimaca.example.toml`.

## Múltiples cuentas del mismo proveedor

Puedes declarar tantos perfiles como suscripciones tengas creando varias secciones en `vaimaca.toml` con el mismo `kind` y distinto `profile_dir` / `env`:

```toml
[providers.claude_cuenta_1]
kind = "claude-code-cli"
priority = 10
roles = ["architect", "implementer"]
profile_dir = "/home/user/.config/vaimaca/profiles/claude-1"

[providers.claude_cuenta_2]
kind = "claude-code-cli"
priority = 9
roles = ["implementer", "reviewer"]
profile_dir = "/home/user/.config/vaimaca/profiles/claude-2"
```

Vaimaca inyectará automáticamente la variable de aislamiento (`CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME`, `CODEX_HOME`, etc.) al lanzar cada subproceso y llevará su estado de cuota/cooldown por separado en `QuotaRouter`.
