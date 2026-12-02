# Protocolo del Control Plane (`vaimaca-daemon`)

`vaimaca daemon start --port 7744` levanta un servidor local desacoplado sobre `127.0.0.1` diseñado para alimentar tanto a `vaimaca-tui` como a futuras interfaces (app de escritorio en **Tauri**, **Web UI** o extensión de **VS Code**).

## Endpoints

| Método y Ruta | Protocolo | Uso |
| :--- | :--- | :--- |
| `GET /health` | REST JSON | Estado del daemon, versión, proyecto y `repo_root`. |
| `POST /rpc` | JSON-RPC 2.0 | Control completo de tareas, proveedores, diffs, merges y Blackboard. |
| `GET /ws` | WebSocket | Stream en tiempo real de `AgentEvent` (turnos, deltas, herramientas, tokens, alertas de cuota). |
| `POST /mcp` | MCP JSON-RPC 2.0 | Servidor embebido del Blackboard para conectar agentes externos (`vaimaca_board_post`, `vaimaca_board_read`, `vaimaca_report_blocker`). |

## Métodos JSON-RPC (`POST /rpc`)

- `state.snapshot` — Devuelve el estado completo (`project_name`, `base_branch`, `providers`, `runs`, `board`, `recent_logs`).
- `providers.list` — Lista todos los perfiles configurados con su estado vivo (`ready`, `busy`, `cooldown`, `degraded`, `disabled`), turnos y `quota_hits`.
- `tasks.list` — Lista todas las tareas persistidas en SQLite WAL.
- `tasks.run` — Lanza una tarea en segundo plano sobre un `git worktree` aislado (`params`: `goal`, opcionales `id`, `role`, `cross_review`, `auto_merge`, `provider`).
- `tasks.diff` — Devuelve `DiffSummary` (`files`, `stat_output`, `has_uncommitted`) de una tarea (`params`: `task_id`).
- `tasks.merge` — Aprueba y hace merge de `vaimaca/<task_id>` a la rama base y limpia el worktree (`params`: `task_id`).
- `tasks.discard` — Descarta la tarea y elimina su worktree (`params`: `task_id`).
- `board.list` / `board.post` — Consulta o publica entradas en el Blackboard SQLite.
