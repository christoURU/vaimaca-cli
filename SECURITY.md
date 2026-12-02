# Seguridad

## Qué hace Vaimaca en tu máquina

Vaimaca lanza CLIs de IA de terceros **sin supervisión** y les pide que modifiquen código. Esos procesos corren con **tus permisos de usuario**: pueden leer y escribir cualquier archivo al que vos tengas acceso, ejecutar comandos y usar la red.

- **Los worktrees aíslan ramas, no el sistema.** Cada tarea trabaja en `.vaimaca/worktrees/<id>` y su propia rama, así que nada llega a tu rama base sin `vaimaca merge`. Pero un agente que ejecuta comandos puede salir de ese directorio.
- **Sin `permission_profile`, cada CLI conserva su modo headless histórico**, y varios no piden confirmación: `agy` corre con `--sandbox --dangerously-skip-permissions`, `aider` con `--yes-always`, `kilo` con `--auto`. Claude Code usa por defecto `acceptEdits` (edita sin preguntar; los comandos pasan por la aprobación de Vaimaca).
- **Perfiles disponibles** (`[providers.X] permission_profile`): `read-only`, `edit`, `edit-test` (más `allowed_commands`) y `full`. `full` desactiva las confirmaciones del CLI. Usá el perfil más restrictivo que te alcance.
- **Cancelar una tarea termina el árbol de procesos del agente.** En Linux alcanza también a los procesos que el agente movió a otro grupo o sesión (lo hace agy con cada comando). En macOS solo se termina el grupo del agente: un proceso que salió de ese grupo puede seguir vivo; revisalo con `ps` si cancelás tareas de agy.
- **Aprobaciones:** con Claude Code, los pedidos de permiso llegan a la TUI (🔐) o a `vaimaca permisos`; las reglas «siempre» quedan guardadas en `.vaimaca/state.sqlite`.

## Superficie de red

- `vaimaca daemon` y `vaimaca mcp serve --port` escuchan **solo en `127.0.0.1`** y **no tienen autenticación**: cualquier proceso local puede enviarles órdenes (lanzar tareas, escribir en el Blackboard). No los dejes corriendo en máquinas compartidas.
- El modo `vaimaca mcp serve --stdio` no abre puertos.

## Secretos

- Vaimaca **no guarda API keys**: las lee de variables de entorno (`api_key_env`) o del almacén de cada CLI.
- Evitá poner claves en `[providers.X.env]` dentro de un `vaimaca.toml` versionado.
- Los informes y logs de cada tarea (`.vaimaca/runs/`, `.vaimaca/artifacts/`) pueden contener fragmentos de tu código y de la salida de los agentes.

## Reportar una vulnerabilidad

No abras un issue público. Usá [GitHub Security Advisories](https://github.com/christoURU/vaimaca-cli/security/advisories/new) del repositorio. Indicá versión, sistema operativo, proveedor involucrado y pasos para reproducir.
