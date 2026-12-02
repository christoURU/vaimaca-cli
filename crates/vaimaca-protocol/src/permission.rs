//! Aprobación humana de permisos que un agente headless pide en plena ejecución.
//!
//! Claude Code en `-p` no puede preguntarle nada a nadie: lo que no está permitido de antemano
//! se rechaza ("… requires approval"). Con `--permission-prompt-tool` Vaimaca recibe cada
//! pedido por MCP, lo guarda en `state.sqlite` y la TUI (o `vaimaca permisos`) lo responde.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Nombre del tool MCP que responde los pedidos de permiso.
pub const PERMISSION_PROMPT_TOOL: &str = "vaimaca_permission_prompt";

/// Pedido de permiso en espera de una decisión humana.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub id: i64,
    pub task_id: String,
    pub provider_id: String,
    pub tool_name: String,
    pub input: Value,
    pub created_at: DateTime<Utc>,
}

impl PermissionRequest {
    /// Lo que pide, legible: el comando para Bash, la ruta para lecturas/ediciones, o el JSON.
    pub fn what(&self) -> String {
        if is_question(&self.tool_name) {
            return questions_of(&self.input)
                .iter()
                .map(|q| q.question.clone())
                .collect::<Vec<_>>()
                .join("\n");
        }
        permission_subject(&self.tool_name, &self.input)
    }
}

/// Herramienta de Claude Code con la que el agente le hace preguntas al usuario. En `-p` llega
/// por `--permission-prompt-tool` como cualquier permiso: no se aprueba sola ni deja reglas,
/// y se responde devolviendo `answers` en `updatedInput` (igual que el `canUseTool` del SDK).
pub const ASK_USER_QUESTION_TOOL: &str = "AskUserQuestion";

pub fn is_question(tool_name: &str) -> bool {
    tool_name == ASK_USER_QUESTION_TOOL
}

/// Una pregunta de `AskUserQuestion`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub question: String,
    pub header: String,
    /// (etiqueta, descripción) de cada opción.
    pub options: Vec<(String, String)>,
    pub multi_select: bool,
}

/// Las preguntas del `input` de `AskUserQuestion` (vacío si no tiene la forma esperada).
pub fn questions_of(input: &Value) -> Vec<Question> {
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    input
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|q| Question {
            question: text(q, "question"),
            header: text(q, "header"),
            options: q
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|o| (text(o, "label"), text(o, "description")))
                .collect(),
            multi_select: q
                .get("multiSelect")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
        .collect()
}

/// `updatedInput` con las respuestas: `answers` es {texto de la pregunta: respuesta}; en las de
/// selección múltiple las etiquetas van separadas por ", ".
pub fn question_answered_input(input: &Value, answers: &Value) -> Value {
    let mut out = input.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("answers".into(), answers.clone());
    }
    out
}

/// Respuesta humana a un pedido.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    /// Esta vez y en los turnos siguientes de la misma tarea (ver [`permission_rules_for`]).
    AllowOnce,
    /// Esta vez y en adelante, en este proyecto (ver [`permission_rules_for`]).
    AllowAlways,
    Deny,
}

impl PermissionDecision {
    pub fn allows(self) -> bool {
        !matches!(self, Self::Deny)
    }
}

/// Lo que se muestra y se recuerda de un pedido: el comando de Bash (sin la descripción ni el
/// timeout, que cambian entre intentos), la ruta o URL de las demás herramientas, o el JSON.
pub fn permission_subject(tool_name: &str, input: &Value) -> String {
    for key in ["command", "file_path", "path", "url", "pattern"] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            return s.trim().to_string();
        }
    }
    let _ = tool_name;
    input.to_string()
}

/// Clave de una regla «siempre»: herramienta + lo que pide (ver [`permission_subject`]).
pub fn permission_rule_key(tool_name: &str, input: &Value) -> String {
    format!(
        "{:016x}",
        crate::tool_input_fingerprint(tool_name, &permission_subject(tool_name, input))
    )
}

/// Comandos que nunca se aprueban solos por falta de respuesta: siempre esperan al humano.
pub const NUNCA_AUTO_APROBAR: &[&str] = &["rm", "ssh"];
/// Subcomandos de git que nunca se aprueban solos.
pub const GIT_NUNCA_AUTO_APROBAR: &[&str] = &["push"];

/// Si un pedido debe esperar la respuesta humana aunque venza la aprobación automática:
/// un Bash que menciona `rm`, `ssh` o `git push` en cualquier parte (también dentro de
/// `sudo …`, `bash -c "…"`, `$(…)` o por ruta como `/bin/rm`). Es conservador a propósito:
/// ante la duda, espera.
pub fn requires_human_answer(tool_name: &str, input: &Value) -> bool {
    if tool_name != "Bash" {
        return false;
    }
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return false;
    };
    let limpio: String = command
        .chars()
        .map(|c| {
            if ";|&()\n`'\"$<>{}\\".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let words: Vec<&str> = limpio
        .split_whitespace()
        .map(|w| w.rsplit('/').next().unwrap_or(w))
        .collect();
    let mut i = 0;
    while i < words.len() {
        let w = words[i];
        if NUNCA_AUTO_APROBAR.contains(&w) {
            return true;
        }
        if w == "git" {
            // Primer argumento que no es opción (-C <dir> y -c <k=v> consumen el siguiente).
            let mut j = i + 1;
            while j < words.len() {
                match words[j] {
                    "-C" | "-c" => j += 2,
                    o if o.starts_with('-') => j += 1,
                    sub => {
                        if GIT_NUNCA_AUTO_APROBAR.contains(&sub) {
                            return true;
                        }
                        break;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

/// Comandos que nunca se generalizan a un prefijo: borran, mueven, salen a la red o al VPS,
/// cambian permisos, matan procesos o ejecutan código arbitrario. Nunca se recuerdan: siempre
/// preguntan. (`timeout` envuelve a otro comando: cuenta el de adentro.)
const SOLO_EXACTO: &[&str] = &[
    "rm",
    "rmdir",
    "mv",
    "dd",
    "shred",
    "truncate",
    "ssh",
    "scp",
    "sftp",
    "rsync",
    "sudo",
    "su",
    "doas",
    "docker",
    "podman",
    "kubectl",
    "curl",
    "wget",
    "nc",
    "ncat",
    "telnet",
    "kill",
    "pkill",
    "killall",
    "chmod",
    "chown",
    "chgrp",
    "mkfs",
    "mount",
    "umount",
    "shutdown",
    "reboot",
    "systemctl",
    "crontab",
    "eval",
    "exec",
    "sh",
    "bash",
    "zsh",
    "fish",
    "source",
    ".",
    "xargs",
    "timeout",
    "nohup",
    "env",
    "nice",
    "setsid",
    "watch",
    "python",
    "python3",
    "node",
    "perl",
    "ruby",
    "php",
    "deno",
    "bun",
    "gh",
    "vaimaca",
    "agy",
    "claude",
    "tee",
];

/// Subcomandos de git que reescriben historia, ramas, el árbol o el remoto: solo exactos.
const GIT_SOLO_EXACTO: &[&str] = &[
    "push",
    "pull",
    "reset",
    "checkout",
    "switch",
    "restore",
    "clean",
    "rebase",
    "merge",
    "cherry-pick",
    "revert",
    "stash",
    "worktree",
    "branch",
    "tag",
    "rm",
    "mv",
    "config",
    "remote",
    "filter-branch",
    "update-ref",
    "gc",
    "prune",
    "reflog",
    "submodule",
    "am",
    "apply",
];

/// Herramientas cuyo prefijo incluye el subcomando (`git diff`, `npx vitest`, `./mvnw test`).
const CON_SUBCOMANDO: &[&str] = &[
    "git",
    "npm",
    "npx",
    "yarn",
    "pnpm",
    "cargo",
    "./mvnw",
    "mvnw",
    "mvn",
    "gradle",
    "./gradlew",
    "go",
    "make",
];

/// Separa un comando de shell en partes (`;`, `&&`, `||`, `|`, `&`, saltos de línea, paréntesis),
/// respetando comillas. `2>&1` y `&>` no cortan.
fn bash_segments(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut simple, mut doble) = (false, false);
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let prev = if i > 0 { chars[i - 1] } else { ' ' };
        let next = chars.get(i + 1).copied().unwrap_or(' ');
        if c == '\\' && !simple {
            cur.push(c);
            if let Some(n) = chars.get(i + 1) {
                cur.push(*n);
            }
            i += 2;
            continue;
        }
        if c == '\'' && !doble {
            simple = !simple;
        } else if c == '"' && !simple {
            doble = !doble;
        }
        let corta = !simple
            && !doble
            && match c {
                ';' | '|' | '\n' | '(' | ')' => true,
                '&' => prev != '>' && next != '>',
                _ => false,
            };
        if corta {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
        } else {
            cur.push(c);
        }
        i += 1;
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// `2>&1`, `>/dev/null`, `2>` o `&>log`: una redirección sin comando.
fn es_redireccion(w: &str) -> bool {
    let sin_fd = w.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
    sin_fd.starts_with('>') || sin_fd.starts_with('<')
}

/// Lo que aporta una parte de un comando de Bash a las reglas.
#[derive(Debug, PartialEq, Eq)]
enum Parte {
    /// No ejecuta nada por sí misma: `done`, `fi`, `for x in a b`, `M=/ruta`, una redirección.
    Nada,
    /// Comando que se recuerda por su nombre (`sed`, `git diff`, `./mvnw test`).
    Prefijo(String),
    /// Comando que nunca se recuerda (rm, ssh, docker, un script por ruta…): siempre pregunta.
    Pregunta,
}

/// Lo que aporta una parte (ver [`Parte`]).
fn segment_prefix(segment: &str) -> Parte {
    let mut words = segment
        .split_whitespace()
        // `JAVA_HOME=/x ./mvnw …`: las asignaciones del principio no son el comando.
        .skip_while(|w| {
            w.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        })
        // `do git show`, `then echo`, `! grep`: la palabra clave no es el comando.
        .skip_while(|w| ["do", "then", "else", "elif", "if", "while", "until", "!"].contains(w))
        .peekable();
    // `M=/ruta` sola, o `done`/`fi` sueltos.
    let Some(&cmd) = words.peek() else {
        return Parte::Nada;
    };
    if ["done", "fi", "esac", "{", "}"].contains(&cmd) {
        return Parte::Nada;
    }
    // `for x in a b`: solo enumera (una sustitución ya hace preguntar en `bash_prefixes`).
    if cmd == "for" {
        return Parte::Nada;
    }
    words.next();
    // `timeout 300 npx vitest …`: lo que cuenta es el comando que envuelve.
    if cmd == "timeout" {
        let mut resto = Vec::new();
        let mut duracion = false;
        while let Some(w) = words.next() {
            if !duracion && matches!(w, "-s" | "--signal" | "-k" | "--kill-after") {
                words.next();
            } else if !duracion && w.starts_with('-') {
            } else if !duracion {
                duracion = true;
            } else {
                resto.push(w);
            }
        }
        return segment_prefix(&resto.join(" "));
    }
    // `$M …` corre lo que diga la variable; comillas o `=` sueltos: la parte se leyó mal.
    if cmd.starts_with('$') || cmd.contains(['"', '\'', '=']) {
        return Parte::Pregunta;
    }
    let base = cmd.rsplit('/').next().unwrap_or(cmd);
    if SOLO_EXACTO.contains(&cmd) || SOLO_EXACTO.contains(&base) {
        return Parte::Pregunta;
    }
    // Un script por ruta (`/tmp/x.sh`, `./deploy.sh`) puede cambiar de contenido.
    if cmd.contains('/')
        && !CON_SUBCOMANDO.contains(&cmd)
        && !cmd.starts_with("./node_modules/.bin/")
    {
        return Parte::Pregunta;
    }
    if ["case", "function", "while", "until"].contains(&cmd) {
        return Parte::Pregunta;
    }
    // find puede borrar o ejecutar cualquier cosa.
    if base == "find"
        && segment
            .split_whitespace()
            .any(|w| matches!(w, "-exec" | "-execdir" | "-delete" | "-ok" | "-okdir"))
    {
        return Parte::Pregunta;
    }
    if !CON_SUBCOMANDO.contains(&cmd) {
        return Parte::Prefijo(cmd.to_string());
    }
    // Primer argumento que no es una opción (git -C <dir> y -c <k=v> consumen el siguiente).
    let mut sub = None;
    while let Some(w) = words.next() {
        if base == "git" && (w == "-C" || w == "-c") {
            words.next();
            continue;
        }
        if !w.starts_with('-') {
            sub = Some(w);
            break;
        }
    }
    let Some(sub) = sub else {
        return Parte::Pregunta;
    };
    if base == "git" && GIT_SOLO_EXACTO.contains(&sub) {
        return Parte::Pregunta;
    }
    // `npm run <script>` y `npm exec <bin>`: el script define lo que corre.
    if ["npm", "yarn", "pnpm"].contains(&base)
        && ["run", "run-script", "exec", "x", "dlx"].contains(&sub)
    {
        return match words.find(|w| !w.starts_with('-')) {
            Some(script) => Parte::Prefijo(format!("{cmd} {sub} {script}")),
            None => Parte::Pregunta,
        };
    }
    Parte::Prefijo(format!("{cmd} {sub}"))
}

/// Saca el cuerpo de los heredocs (`<<'EOF' … EOF`): son datos del comando, no comandos.
fn sin_heredocs(command: &str) -> String {
    let mut out = String::new();
    let mut fin: Option<String> = None;
    for line in command.lines() {
        if let Some(f) = &fin {
            if line.trim() == f {
                fin = None;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
        if let Some(pos) = line.find("<<") {
            let resto = line[pos + 2..].trim_start_matches(['-', '<']).trim_start();
            let marca: String = resto
                .trim_start_matches(['\'', '"'])
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !marca.is_empty() {
                fin = Some(marca);
            }
        }
    }
    out
}

/// Partes de un comando de Bash, sin heredocs ni redirecciones sueltas.
fn bash_partes(command: &str) -> Vec<Parte> {
    bash_segments(&sin_heredocs(command))
        .iter()
        // `( … ) 2>&1` deja una parte que es solo redirección: no es un comando.
        .filter(|seg| !seg.split_whitespace().all(es_redireccion))
        .map(|seg| segment_prefix(seg))
        .collect()
}

/// Prefijos de todas las partes de un comando de Bash, sin repetir, o None si alguna parte
/// siempre pregunta (o hay sustitución de comandos, que puede ejecutar cualquier cosa).
pub fn bash_prefixes(command: &str) -> Option<Vec<String>> {
    if ["$(", "`", "<(", ">("].iter().any(|s| command.contains(s)) {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for parte in bash_partes(command) {
        match parte {
            Parte::Nada => {}
            Parte::Pregunta => return None,
            Parte::Prefijo(p) => {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Prefijos que deja aprobar un comando: los de cada parte que se puede recordar. Las partes
/// que siempre preguntan (rm, ssh, docker…) no dejan nada, ni se guarda el comando entero.
fn bash_prefijos_recordables(command: &str) -> Vec<String> {
    // Con sustitución de comandos las comillas se anidan y las partes se leen mal: solo se
    // recuerda lo que va antes de la primera (el comando igual vuelve a preguntar entero).
    let corte = ["$(", "`", "<(", ">("]
        .iter()
        .filter_map(|s| command.find(s))
        .min()
        .unwrap_or(command.len());
    let mut out: Vec<String> = Vec::new();
    for parte in bash_partes(&command[..corte]) {
        if let Parte::Prefijo(p) = parte {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// Si un prefijo guardado (`git show`, `cd`) sigue siendo uno que la lógica actual recuerda.
pub fn bash_prefix_vigente(prefix: &str) -> bool {
    bash_prefixes(prefix).is_some_and(|ps| ps == [prefix])
}

/// Clave de una regla por prefijo de Bash.
pub fn bash_prefix_rule_key(prefix: &str) -> String {
    format!("bash-prefix:{prefix}")
}

/// Reglas (clave, lo que se muestra) que deja una aprobación: en Bash, el prefijo de cada parte
/// que se puede recordar (nunca el comando entero); en las demás herramientas, el pedido exacto.
pub fn permission_rules_for(tool_name: &str, input: &Value) -> Vec<(String, String)> {
    if is_question(tool_name) {
        return Vec::new();
    }
    if tool_name == "Bash" {
        return bash_prefijos_recordables(&permission_subject(tool_name, input))
            .into_iter()
            .map(|p| (bash_prefix_rule_key(&p), format!("{p} *")))
            .collect();
    }
    vec![(
        permission_rule_key(tool_name, input),
        permission_subject(tool_name, input),
    )]
}

/// Un pedido está cubierto si es Bash y el prefijo de cada una de sus partes está en `keys`
/// (una parte que siempre pregunta lo deja sin cubrir), o si no es Bash y su clave exacta está.
pub fn permission_covered_by(tool_name: &str, input: &Value, keys: &dyn Fn(&str) -> bool) -> bool {
    if is_question(tool_name) {
        return false;
    }
    // Bash nunca se cubre por el comando exacto: solo por el prefijo de cada parte.
    if tool_name == "Bash" {
        return bash_prefixes(&permission_subject(tool_name, input))
            .is_some_and(|ps| ps.iter().all(|p| keys(&bash_prefix_rule_key(p))));
    }
    keys(&permission_rule_key(tool_name, input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pre(c: &str) -> Option<Vec<String>> {
        bash_prefixes(c)
    }

    #[test]
    fn rm_ssh_y_git_push_nunca_se_aprueban_solos() {
        let bash = |c: &str| requires_human_answer("Bash", &json!({ "command": c }));
        for c in [
            "rm -rf build",
            "sudo rm /etc/x",
            "/bin/rm a",
            "cd x && rm a.txt",
            "bash -c \"rm -rf /tmp/a\"",
            "ssh root@vps uptime",
            "echo $(ssh vps hostname)",
            "git push origin main",
            "git -C ../repo push",
            "git -c user.name=x push --force",
            "timeout 20 ssh vps 'docker ps'",
        ] {
            assert!(bash(c), "debería esperar: {c}");
        }
        for c in [
            "npm run build",
            "git status && git diff",
            "git log --oneline",
            "cargo test",
            "ls -la src/rm-old",
            "grep -rn rmdir .",
            "git pull",
        ] {
            assert!(!bash(c), "no debería esperar: {c}");
        }
        assert!(!requires_human_answer(
            "Write",
            &json!({ "file_path": "rm" })
        ));
    }

    #[test]
    fn prefijos_de_comandos_comunes() {
        assert_eq!(
            pre("sed -n 1,20p a.txt | tail -5").unwrap(),
            vec!["sed", "tail"]
        );
        assert_eq!(
            pre(
                "cd acme/dashboard/backend && JAVA_HOME=/x ./mvnw -q test -Dtest=A 2>&1 | tail -20"
            )
            .unwrap(),
            vec!["cd", "./mvnw test", "tail"]
        );
        assert_eq!(
            pre("git -C /repo diff --stat HEAD~1").unwrap(),
            vec!["git diff"]
        );
        assert_eq!(
            pre("npm run lint; echo $?").unwrap(),
            vec!["npm run lint", "echo"]
        );
        assert_eq!(
            pre("npx vitest run src/a.test.tsx").unwrap(),
            vec!["npx vitest"]
        );
        assert_eq!(
            pre("(npx tsc --noEmit; echo TSC=$?)").unwrap(),
            vec!["npx tsc", "echo"]
        );
        assert_eq!(pre("grep -n 'a|b; c' x").unwrap(), vec!["grep"]);
    }

    #[test]
    fn redirecciones_sueltas_y_scripts_por_ruta() {
        assert_eq!(
            pre("(npx tsc --noEmit; echo X) 2>&1").unwrap(),
            vec!["npx tsc", "echo"]
        );
        assert_eq!(
            pre("./node_modules/.bin/vitest run a").unwrap(),
            vec!["./node_modules/.bin/vitest"]
        );
        assert!(pre("/tmp/mut-scripts/run.sh r1").is_none());
        assert!(pre("./deploy.sh prod").is_none());
    }

    #[test]
    fn lo_peligroso_queda_solo_exacto() {
        for c in [
            "rm -rf build",
            "ssh root@vps uptime",
            "git push origin main",
            "git reset --hard",
            "ls; curl https://x",
            "echo $(cat secret)",
            "cat a `whoami`",
            "find . -name x -delete",
            "python3 -c 'import os'",
            "timeout 10 rm -rf x",
            "for c in $(ls); do git show $c; done",
            "npm run",
            "ls | xargs rm",
        ] {
            assert!(pre(c).is_none(), "{c} no debía generalizarse");
        }
    }

    #[test]
    fn la_regla_por_prefijo_cubre_variantes_y_no_mas() {
        let ok = json!({"command": "sed -n 1,20p a.txt | tail -5"});
        let reglas: Vec<String> = permission_rules_for("Bash", &ok)
            .into_iter()
            .map(|r| r.0)
            .collect();
        let tiene = |k: &str| reglas.iter().any(|r| r == k);
        assert!(permission_covered_by(
            "Bash",
            &json!({"command": "sed -n 5,9p otro.rs"}),
            &tiene
        ));
        assert!(permission_covered_by(
            "Bash",
            &json!({"command": "tail -n 3 x | sed 's/a/b/'"}),
            &tiene
        ));
        // Una parte nueva (wc) o peligrosa (rm) no está cubierta.
        assert!(!permission_covered_by(
            "Bash",
            &json!({"command": "sed -n 1p a | wc -l"}),
            &tiene
        ));
        assert!(!permission_covered_by(
            "Bash",
            &json!({"command": "sed -n 1p a; rm -rf /"}),
            &tiene
        ));
        // Lo peligroso no deja regla, ni exacta: siempre vuelve a preguntar.
        assert!(permission_rules_for("Bash", &json!({"command": "rm -rf build"})).is_empty());
        assert!(!permission_covered_by(
            "Bash",
            &json!({"command": "rm -rf build"}),
            &|k| k == permission_rule_key("Bash", &json!({"command": "rm -rf build"}))
        ));
    }

    #[test]
    fn se_recuerda_cada_comando_y_no_el_comando_entero() {
        let reglas = |c: &str| -> Vec<String> {
            permission_rules_for("Bash", &json!({ "command": c }))
                .into_iter()
                .map(|r| r.1)
                .collect()
        };
        // Lo peligroso no se guarda, pero los demás comandos sí.
        assert_eq!(
            reglas("cd /repo && docker rm -f x >/dev/null && echo ok; diff a b"),
            vec!["cd *", "echo *", "diff *"]
        );
        assert_eq!(
            reglas("M=/repo/src\nsleep 16; ssh vps uptime | head -3"),
            vec!["sleep *", "head *"]
        );
        // El cuerpo del heredoc es dato, no comandos.
        assert_eq!(
            reglas("cd x && python3 - <<'EOF'\nimport re\np='a'; s=open(p)\nEOF\nls"),
            vec!["cd *", "ls *"]
        );
        assert_eq!(
            reglas("B=src; for f in a b; do git show dev:$B/$f | grep -n x; done"),
            vec!["git show *", "grep *"]
        );
        assert_eq!(reglas("timeout 300 npx vitest run a"), vec!["npx vitest *"]);
        assert!(reglas("rm -rf build").is_empty());
        // Una variable como comando no se recuerda; tras una sustitución tampoco se lee nada.
        assert_eq!(reglas("M='docker exec x'; $M ls; wc -l a"), vec!["wc *"]);
        assert_eq!(
            reglas(r#"cd r && if [ "$(git rev-parse "$f")" = x ]; then c=SAME; fi"#),
            vec!["cd *", "[ *"]
        );
        // Y lo que se guardó cubre las variantes.
        assert_eq!(pre("M=/x; cd $M && ls -la").unwrap(), vec!["cd", "ls"]);
        assert_eq!(
            pre("timeout -s KILL 20 npx tsc --noEmit").unwrap(),
            vec!["npx tsc"]
        );
    }

    #[test]
    fn la_regla_ignora_descripcion_y_timeout_de_bash() {
        let a = json!({"command": "npm run lint", "description": "Run ESLint", "timeout": 600000});
        let b = json!({"command": "npm run lint", "description": "Lint otra vez"});
        let c = json!({"command": "npm run lint; rm -rf /"});
        assert_eq!(
            permission_rule_key("Bash", &a),
            permission_rule_key("Bash", &b)
        );
        assert_ne!(
            permission_rule_key("Bash", &a),
            permission_rule_key("Bash", &c)
        );
        assert_ne!(
            permission_rule_key("Bash", &a),
            permission_rule_key("Read", &a)
        );
        assert_eq!(permission_subject("Bash", &a), "npm run lint");
    }

    #[test]
    fn las_preguntas_se_leen_y_no_dejan_reglas() {
        let input = json!({ "questions": [{
            "question": "¿Quién configura?",
            "header": "Config",
            "multiSelect": true,
            "options": [
                { "label": "Admin", "description": "solo admin" },
                { "label": "Gerente", "description": "también gerente" }
            ]
        }]});
        let qs = questions_of(&input);
        assert_eq!(qs.len(), 1);
        assert!(qs[0].multi_select);
        assert_eq!(qs[0].options[1].0, "Gerente");
        assert!(permission_rules_for(ASK_USER_QUESTION_TOOL, &input).is_empty());
        assert!(!permission_covered_by(
            ASK_USER_QUESTION_TOOL,
            &input,
            &|_| true
        ));
        let out =
            question_answered_input(&input, &json!({ "¿Quién configura?": "Admin, Gerente" }));
        assert_eq!(out["answers"]["¿Quién configura?"], "Admin, Gerente");
        assert_eq!(out["questions"], input["questions"]);
    }
}
