//! Ciclo de vida del árbol de procesos de un agente.
//!
//! Un CLI agéntico lanza shells, builds y suites de tests. Matar solo al proceso del CLI deja
//! esos descendientes huérfanos (colgados de init) consumiendo CPU, como el `vitest` de
//! `verificar-t5` que siguió corriendo con 7 workers después de que el monitor cortó el turno.
//! Por eso cada agente arranca en su propio grupo de procesos y se termina el grupo entero.

use std::time::Duration;
use tokio::process::{Child, Command};

/// Gracia entre SIGTERM y SIGKILL para que el árbol cierre limpio.
const TERM_GRACE: Duration = Duration::from_secs(2);

/// Lanza el proceso en una sesión nueva (`setsid`): es líder de su propio grupo, así que sus
/// descendientes (que heredan el grupo) se terminan juntos con [`kill_tree`]. Se usa una sesión
/// y no solo un grupo para que no quede como grupo de fondo de la terminal de la TUI: si algo
/// intentara leer `/dev/tty`, fallaría con error en vez de quedar detenido por SIGTTIN.
pub fn own_process_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    // SAFETY: entre fork y exec solo se llama a setsid, que es async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

/// Termina al proceso y a todos sus descendientes: SIGTERM, espera breve y SIGKILL.
///
/// No alcanza con el grupo: agy lanza cada comando de herramienta en su propio grupo de
/// procesos (y algunos CLIs hacen `setsid` otra vez), así que `killpg` dejaba vivos un
/// `tsc`/`lint`/build. Por eso, antes de señalar nada, se junta en Linux el árbol completo vía
/// `/proc`: los de la misma sesión o grupo y todos los descendientes por `ppid` (hay que
/// hacerlo antes, porque al morir el padre los hijos pasan a init y se pierde el parentesco).
/// Si el proceso no se lanzó con [`own_process_group`], igual termina a sus descendientes.
pub async fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // Mientras no se haga `wait`, el líder (aunque sea zombi) reserva el pid y el pgid,
        // así que no hay riesgo de señalar a un grupo ajeno que haya reutilizado el número.
        let pgid = pid as libc::pid_t;
        let tree = collect_tree(pgid);
        // SAFETY: kill/killpg solo envían una señal; un pid o grupo inexistente devuelve ESRCH.
        unsafe {
            libc::killpg(pgid, libc::SIGTERM);
            for p in &tree {
                libc::kill(*p, libc::SIGTERM);
            }
        }
        let deadline = tokio::time::Instant::now() + TERM_GRACE;
        while tokio::time::Instant::now() < deadline
            && (group_has_live_members(pgid) || tree.iter().any(|p| is_live(*p)))
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
            for p in &tree {
                if is_live(*p) {
                    libc::kill(*p, libc::SIGKILL);
                }
            }
        }
    }
    let _ = child.kill().await;
}

/// (pid, estado, ppid, pgrp, sesión) de cada proceso visible en `/proc`.
#[cfg(unix)]
fn proc_table() -> Vec<(i32, char, i32, i32, i32)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // Formato: pid (comm) estado ppid pgrp sesión ...; `comm` puede tener espacios o paréntesis.
        let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
            continue;
        };
        let f: Vec<&str> = rest.split_whitespace().take(4).collect();
        if f.len() < 4 {
            continue;
        }
        let state = f[0].chars().next().unwrap_or('?');
        let num = |s: &str| s.parse::<i32>().unwrap_or(-1);
        out.push((pid, state, num(f[1]), num(f[2]), num(f[3])));
    }
    out
}

/// Todos los procesos del árbol de `root` (sin incluirlo): misma sesión o grupo, o
/// descendientes por `ppid` aunque hayan cambiado de grupo o de sesión.
#[cfg(unix)]
fn collect_tree(root: i32) -> Vec<i32> {
    let table = proc_table();
    let mut set: std::collections::BTreeSet<i32> = table
        .iter()
        .filter(|(pid, _, _, pgrp, sid)| *pid != root && (*sid == root || *pgrp == root))
        .map(|(pid, ..)| *pid)
        .collect();
    let mut frontier: Vec<i32> = vec![root];
    frontier.extend(set.iter().copied());
    while let Some(parent) = frontier.pop() {
        for (pid, _, ppid, _, _) in &table {
            if *ppid == parent && *pid != root && set.insert(*pid) {
                frontier.push(*pid);
            }
        }
    }
    set.into_iter().collect()
}

#[cfg(unix)]
fn is_live(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, r)| !r.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

/// Hay algún miembro del grupo que no sea zombi (en Linux, vía /proc; en otros Unix se asume
/// que sí y se espera la gracia completa).
#[cfg(unix)]
fn group_has_live_members(pgid: libc::pid_t) -> bool {
    if !std::path::Path::new("/proc/self/stat").exists() {
        return true;
    }
    proc_table()
        .iter()
        .any(|(_, state, _, pgrp, _)| *pgrp == pgid && *state != 'Z')
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn alive(pid: i32) -> bool {
        // Vivo y no zombi. Con `ps` y no `/proc` para que también corra en macOS.
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .map(|o| {
                let stat = String::from_utf8_lossy(&o.stdout);
                let stat = stat.trim();
                !stat.is_empty() && !stat.starts_with('Z')
            })
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn kill_tree_termina_tambien_a_los_nietos() {
        // sh lanza un `sleep` en segundo plano (nieto del test) e imprime su pid.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 300 & echo $!; wait"])
            .stdout(Stdio::piped())
            .stdin(Stdio::null());
        own_process_group(&mut cmd);
        let mut child = cmd.spawn().expect("sh");
        let mut out = tokio::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut out, &mut line)
            .await
            .unwrap();
        let grandchild: i32 = line.trim().parse().expect("pid del nieto");
        assert!(alive(grandchild));

        let started = std::time::Instant::now();
        kill_tree(&mut child).await;
        assert!(started.elapsed() < TERM_GRACE + Duration::from_secs(1));
        // El nieto queda huérfano un instante hasta que init lo recoge.
        for _ in 0..20 {
            if !alive(grandchild) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("el nieto {grandchild} sigue vivo tras kill_tree");
    }

    // Solo Linux: el árbol por `ppid` sale de `/proc` (y macOS no trae el comando `setsid`).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn kill_tree_alcanza_a_los_que_cambian_de_grupo() {
        // Como agy: el comando de la herramienta corre en su propio grupo de procesos.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "setsid sleep 300 & echo $!; wait"])
            .stdout(Stdio::piped())
            .stdin(Stdio::null());
        own_process_group(&mut cmd);
        let mut child = cmd.spawn().expect("sh");
        let mut out = tokio::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut out, &mut line)
            .await
            .unwrap();
        let grandchild: i32 = line.trim().parse().expect("pid del nieto");
        // Esperar a que `setsid` haga exec de `sleep` en su sesión nueva.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(alive(grandchild));
        kill_tree(&mut child).await;
        for _ in 0..40 {
            if !alive(grandchild) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::process::Command::new("kill")
            .arg(grandchild.to_string())
            .status();
        panic!("el nieto {grandchild} en otra sesión sigue vivo tras kill_tree");
    }
}
