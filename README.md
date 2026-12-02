# Vaimaca CLI

**Vaimaca CLI** (`vaimaca`) es un **Meta-Orquestador Multi-Agente en Rust** diseñado para coordinar múltiples cuentas y suscripciones de IA (Claude Pro/Max, Google AI Pro vía `agy`, ChatGPT Plus/Pro vía `codex`, GitHub Copilot, OpenCode, Gemini CLI, APIs y modelos locales) trabajando en conjunto sobre un mismo repositorio sin saturar los límites de cuota de una sola cuenta.

## Principios clave

- **Motor desacoplado (`vaimaca-daemon`):** Orquestación, estado y enrutamiento de cuotas viven en un núcleo independiente; CLI, TUI (`Ratatui`) y futuras UIs (Tauri / Web / VS Code) son clientes ligeros.
- **BYO-CLI + API/Local Fallback (cero scraping web):** Coordina CLIs oficiales autenticadas con tus suscripciones, más adaptadores ACP, CLI genéricos y APIs (OpenAI-compatible, Anthropic, Gemini REST, Ollama).
- **Aislamiento por `git worktree`:** Cada subtarea corre en su propia rama y worktree bajo `.vaimaca/worktrees/<task-id>`.
- **Failover estructurado (`HandoffPacket`):** Cuando un proveedor alcanza su cuota (`429` / rate limit / ventana agotada), Vaimaca pausa el turno, construye un paquete de relevo compacto y continúa con otro proveedor sin re-enviar historiales crudos.
- **Balanceo automático multi-cuenta (`QuotaRouter`):** Estrategia `balanced` por defecto que alterna tareas nuevas entre cuentas de prioridad equivalente (p. ej. `agy_cli` y `claude_code_cli`) sin perder afinidad dentro de una misma tarea ni sacrificar el failover ante cuota agotada.
- **Swarm multi-agente automático:** Descubre agentes personalizados del proyecto (`.claude/agents/`, `.gemini/agents/`, `.vaimaca/agents/`), descompone objetivos complejos en un DAG de subtareas especializadas (`vaimaca plan` / `vaimaca swarm` / tecla `s` en TUI) y las ejecuta en paralelo en worktrees aislados.
- **Blackboard MCP local (`vaimaca-mcp`):** Memoria compartida agnóstica del modelo para contratos y avances entre agentes en paralelo.

## Ahorro de suscripciones

- **Cuotas recordadas entre ejecuciones y proyectos:** los límites alcanzados (con la hora real de reinicio, p. ej. `resets 6:10pm`) y los turnos consumidos se guardan por cuenta en `~/.local/state/vaimaca/accounts.sqlite`.
- **Ruteo por costo (`strategy = "cheapest-capable"`):** cada proveedor declara `tier` (free, pro, max, pay-per-use, local); las tareas `complexity = "low"` van a lo gratis y las `"high"` a lo pro.
- **Modelo por complejidad:** `[providers.X.models] low/medium/high`.
- **Presupuesto propio por ventana:** `[providers.X.budget] window_hours / max_turns`.
- **Relevos comprimidos:** un proveedor local o gratis con rol `handoff-summarizer` resume el `HandoffPacket`.
- **Permisos headless:** `permission_profile = read-only | edit | edit-test | full` y `allowed_commands`.

## Orquestador y exclusión entre agentes

- **Sin solapamientos:** cada ejecución reserva su tarea y sus `owned_paths` en `.vaimaca/state.sqlite` (con renovación y detección de procesos muertos). Otra ejecución —otra terminal, la TUI o el daemon— no puede tomar la misma tarea ni rutas que se pisen: el DAG la deja en espera y la reintenta; `merge` y `discard` se niegan mientras corre.
- **Flujo de trabajo:** `.vaimaca/workflow.toml` si existe; si no, se deduce de `AGENTS.md` / `CLAUDE.md` / `DEVELOPMENT_WORKFLOW.md` y de los agentes del proyecto (arquitecto, revisor adversarial, gate de release); sin nada de eso, el flujo por defecto orquestador-trabajadores (diseñar si cruza componentes → implementar en paralelo → revisar con otro proveedor).
- **Watchdog de agentes atascados:** cada turno corre vigilado; si el agente se cuelga (sin eventos), entra en bucle con la misma herramienta o se pasa de la duración máxima, se corta ese turno y la tarea pasa a otro proveedor con su `HandoffPacket`; si reincide, queda bloqueada con «Monitor: …». En Pixel HQ lo representa un bulldog que duerme, vigila, gruñe o ladra (`[guardrails.watchdog]`).
- **Compuertas deterministas:** diseño previo, revisión de cada entrega y gate final se agregan al plan aunque el LLM las omita.

## Estructura del Workspace

```text
vaimaca-cli/
├── Cargo.toml
├── vaimaca.example.toml
├── docs/
│   ├── architecture.md
│   └── spike-cli-findings.md
└── crates/
    ├── vaimaca-protocol/   # Contratos puros, esquema vaimaca.toml, IPC, HandoffPacket
    ├── vaimaca-core/       # QuotaRouter, DagScheduler, HandoffBuilder, Guardrails/LoopDetector
    ├── vaimaca-git/        # Gestión segura de git worktrees y diffs
    ├── vaimaca-adapters/   # Trait AgentAdapter, catálogo de 18+ proveedores, probes y MockAdapter
    ├── vaimaca-mcp/        # Blackboard compartido (servidor MCP local)
    ├── vaimaca-daemon/     # Control plane persistente y event bus
    ├── vaimaca-tui/        # Interfaz terminal interactiva con Ratatui
    └── vaimaca-cli/        # Binario principal `vaimaca`
```

> **Estado:** experimental (0.2). Se usa a diario en proyectos reales, pero la configuración y el formato de estado pueden cambiar entre versiones.

## Requisitos

- **Linux o macOS.** Windows no está soportado: el control de los procesos de cada agente usa sesiones y grupos de procesos de Unix (WSL2 debería funcionar, sin probar). En macOS, cancelar una tarea puede dejar vivos procesos que el agente sacó de su grupo (ver [SECURITY.md](SECURITY.md)).
- **git** 2.38 o superior (worktrees y `merge-tree`).
- **Al menos un agente con sesión iniciada:** un CLI (`claude`, `agy`, `codex`, `opencode`, `gemini`, `copilot`…) o una API key en el entorno (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`…). Vaimaca no inicia sesión por vos: usa las cuentas que ya tenés.

## Instalación

Binario precompilado (Linux x86_64, macOS Apple Silicon e Intel) desde [Releases](https://github.com/christoURU/vaimaca-cli/releases):

```bash
tar xzf vaimaca-<versión>-<plataforma>.tar.gz
install -m 755 vaimaca-<versión>-<plataforma>/vaimaca ~/.local/bin/
vaimaca --version
```

Desde el código (Rust estable):

```bash
cargo install --git https://github.com/christoURU/vaimaca-cli vaimaca-cli
```

## Primeros pasos

```bash
cd mi-proyecto                 # cualquier repositorio git
vaimaca init                   # detecta tus CLIs y genera vaimaca.toml
vaimaca doctor                 # verifica git, CLIs, sesiones y API keys
vaimaca run "Agregar un endpoint /health con su test" --verify "cargo test"
vaimaca diff <task-id>         # revisar lo que hizo el agente en su worktree
vaimaca merge <task-id>        # o `vaimaca discard <task-id>`
vaimaca tui                    # lo mismo, en la interfaz interactiva
```

Cada tarea trabaja en su rama `vaimaca/<task-id>` dentro de `.vaimaca/worktrees/`; nada llega a tu rama base sin `merge`. Agregá `.vaimaca/` y `vaimaca.toml` a `.git/info/exclude` si no querés versionarlos. Para más proveedores, cuentas y perfiles de permisos, ver [`vaimaca.example.toml`](vaimaca.example.toml).

**Antes de usarlo en un repositorio que te importe, leé [SECURITY.md](SECURITY.md):** los agentes corren sin supervisión y algunos CLIs, sin `permission_profile`, se ejecutan sin pedir confirmación.

## Comandos disponibles (Hitos 0 → 4)

```bash
# Abrir el panel interactivo TUI (Ratatui: monitor de estado `o` —qué se hace, por qué, para qué, qué sigue, qué falta y qué le toca—, tareas, cuotas, vista DAG `d`, exportar `e`, Pixel HQ `p`, agentes `a`, swarm `s`, relanzar `r`, diffs y merge HITL)
vaimaca tui
vaimaca tui --pixel

# Levantar el daemon persistente desacoplado (JSON-RPC + WebSocket + MCP embebido en 127.0.0.1:7744)
vaimaca daemon start --port 7744

# Diagnosticar entorno, git, CLIs instalados, claves API y endpoints locales
vaimaca doctor --all

# Agregar una segunda cuenta aislada del mismo proveedor (ej. segunda cuenta Claude Pro)
vaimaca profile add claude_cuenta_2 --kind claude-code-cli --priority 9
vaimaca profile list

# Ver catálogo completo de 20 proveedores soportados
vaimaca providers

# Generar vaimaca.toml autodetectando los CLIs instalados en tu máquina
vaimaca init

# Ver los agentes especializados detectados en este proyecto (.claude/agents/, .gemini/agents/, .vaimaca/agents/)
vaimaca agents

# Ejecutar una tarea con un agente específico del proyecto (o tecla `a` en `vaimaca tui`)
vaimaca run "Auditar migraciones SQL" --agent mi-agente-db

# Descomponer una tarea en subtareas multi-agente (planificar primero o lanzar el Swarm directamente)
vaimaca plan "Agregar métricas de conversión en backend y dashboard"

# Ejecutar una tarea real en un git worktree aislado con Cross-Review y failover automático
vaimaca run "Implementar endpoint /health" --verify "cargo test" --cross-review

# Orquestar un DAG multi-tarea en paralelo con Blackboard MCP embebido y anti-colisión de archivos
vaimaca dag template
vaimaca dag run dag.example.toml --cross-review --auto-merge

# Consultar o publicar contratos compartidos en el Blackboard SQLite (WAL)
vaimaca board post api:/v1/users "Devuelve {id, email, role}"
vaimaca board list

# Levantar el servidor MCP local del Blackboard (stdio o HTTP JSON-RPC)
vaimaca mcp serve --stdio
vaimaca mcp serve --port 7788

# Panel de cuotas y ahorro (estado por cuenta, reinicio, presupuesto y % de turnos gratis)
vaimaca quota
vaimaca run "Actualizar el README" --complexity low

# Informe completo de una tarea (respuesta, revisión y ruteo); `--out` lo guarda en Markdown
vaimaca show <task-id> --out informe.md

# Reanudar un plan DAG cortado (saltea lo ya mergeado, relanza lo fallido)
vaimaca dag run plan.toml --auto-merge --resume

# Swarm = el orquestador: objetivo o documento de plan → flujo del proyecto → DAG con compuertas → ejecución sin solapamientos → síntesis
# En la TUI: [s] planifica y muestra una vista previa ([Enter] ejecuta, [a] auto-merge, [Esc] guarda); [S] reanuda el último plan.
vaimaca workflow                 # muestra el flujo detectado (AGENTS.md, agentes .claude/agents/ o el por defecto)
vaimaca workflow --init          # lo fija en .vaimaca/workflow.toml para editarlo
vaimaca swarm PLAN.md --dry-run      # (`vaimaca orchestrate` es un alias)
vaimaca swarm --resume .vaimaca/plans/plan-XXXX.toml --auto-merge

# Revisar estado (oculta lo terminado; --all lo muestra; --full da objetivo y ruteo), diff, relanzar, merge o descartar
vaimaca status
vaimaca diff <task-id>
vaimaca retry <task-id>
vaimaca merge <task-id>
vaimaca discard <task-id>

# Validar tu archivo vaimaca.toml o simular un failover sin gastar tokens
vaimaca config validate
vaimaca simulate-failover
```

## Documentación y Licencia

- Arquitectura: [docs/architecture.md](docs/architecture.md)
- Guía de adaptadores y múltiples cuentas: [docs/adapters.md](docs/adapters.md)
- Protocolo del daemon (JSON-RPC / WebSocket / MCP): [docs/rpc-protocol.md](docs/rpc-protocol.md)
- Contribuir: [CONTRIBUTING.md](CONTRIBUTING.md) · Cambios: [CHANGELOG.md](CHANGELOG.md)
- Licencia dual: [MIT](LICENSE-MIT) o [Apache-2.0](LICENSE-APACHE)
