# Arquitectura de Vaimaca CLI

Vaimaca CLI es un meta-orquestador multi-agente escrito en Rust con motor desacoplado (`vaimaca-daemon`), clientes ligeros (`vaimaca-cli` y `vaimaca-tui` con Ratatui), aislamiento real por `git worktree`, servidor MCP local embebido (`vaimaca-mcp`) y enrutamiento inteligente consciente de cuotas (`QuotaRouter`).

## Subsistemas

1. **`vaimaca-protocol`**: Contratos puros serializables (`serde`), esquema declarativo `vaimaca.toml`, tipos de tareas/DAG, `HandoffPacket`, eventos de streaming, clasificación de errores de cuota/autenticación y mensajes JSON-RPC para IPC.
2. **`vaimaca-core`**:
   - `QuotaRouter`: Máquina de estados por cuenta/perfil (`Ready`, `Busy`, `Cooldown`, `Degraded`, `Disabled`) y función de scoring `RoleAffinity + ContextFit + QuotaHeadroom - HandoffPenalty`.
   - `DagScheduler`: Cola topológica de subtareas con validación de colisión de `owned_paths`.
   - `HandoffBuilder`: Generación determinista de `HandoffPacket` compacto al ocurrir failover o cambio de fase.
   - `Guardrails` + `LoopDetector`: Presupuestos de turnos/handoffs/tiempo y detección de errores repetidos por hash.
3. **`vaimaca-git`**: Wrapper sobre `git` CLI (`tokio::process`) para gestionar `.vaimaca/worktrees/<task-id>`, ramas `vaimaca/<task-id>`, estadísticas de diff y merge controlado.
4. **`vaimaca-adapters`**: Trait unificado `AgentAdapter`, catálogo extensible de 18+ proveedores (CLIs oficiales, ACP genérico, CLI custom, APIs y modelos locales), clasificador unificado de errores de cuota, sistema de diagnóstico (`probe`) y `MockAdapter` determinista para tests.
5. **`vaimaca-mcp`**: Blackboard compartido para coordinar contratos, decisiones y bloqueos entre agentes paralelos.
6. **`vaimaca-daemon`**: Control plane persistente (Tokio + Event Bus + IPC) desacoplado de la interfaz.
7. **`vaimaca-tui`**: Interfaz terminal con Ratatui (DAG, semáforo de cuotas, logs streaming y aprobación HITL de diffs).
8. **`vaimaca-cli`**: Binario `vaimaca` (`doctor`, `providers`, `init`, `config`, `simulate-failover`, y en próximos hitos `run`, `status`, `tui`, `daemon`).

## Hitos de Implementación

- **Hito 0 (Actual):** Spike real de CLIs, scaffolding del Cargo workspace, catálogo completo de proveedores, `vaimaca doctor`, `vaimaca providers`, `vaimaca init`, `vaimaca config validate` y `vaimaca simulate-failover`.
- **Hito 1:** Ejecución real de turnos con `vaimaca-git` (worktrees), adaptadores reales (`ClaudeCode`, `AgyCli`, `OpenCode`, `Codex`, `ApiAdapter`) y failover real por cuota en una tarea.
- **Hito 2:** Planificador DAG, servidor MCP local activo sobre HTTP/stdio, Cross-Review entre proveedores distintos y persistencia SQLite (WAL).
- **Hito 3:** Daemon persistente sobre Unix Domain Socket / WebSocket + TUI interactiva completa con Ratatui.
- **Hito 4:** Multi-perfil avanzado, documentación Open Source y protocolo público para Tauri / Web UI / VS Code.
