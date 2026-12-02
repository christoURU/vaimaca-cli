use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;
use vaimaca_protocol::{
    AdapterCapabilities, AdapterError, AgentRole, Complexity, ProviderConfig, ProviderState,
    QuotaScope, RoutingConfig, RoutingStrategy, TaskRecord,
};

/// Cooldown de un error de facturación sin hora de reintento: hasta que alguien lo resuelva.
const BILLING_COOLDOWN_HOURS: i64 = 6;

#[derive(Debug, Clone)]
pub struct ProviderSlot {
    pub id: String,
    pub config: ProviderConfig,
    pub capabilities: AdapterCapabilities,
    pub state: ProviderState,
    pub turns_completed: u64,
    pub quota_hits: u32,
    pub last_assigned_at: Option<DateTime<Utc>>,
    /// Tareas de este proceso que usan la cuenta ahora.
    pub active: usize,
    /// Tareas de otros procesos de Vaimaca que usan la misma cuenta (registro global).
    pub external: usize,
}

impl ProviderSlot {
    /// Tareas que usan la cuenta sumando todos los procesos.
    pub fn load(&self) -> usize {
        self.active + self.external
    }

    /// Le queda lugar para otra tarea (`max_concurrent`).
    pub fn has_room(&self) -> bool {
        self.load() < self.config.capacity()
    }
}

/// Cuánto pesa la carga de una cuenta (tareas activas / capacidad) al elegir: alcanza para que
/// una cuenta ociosa de prioridad algo menor gane a otra ocupada a medias.
const LOAD_WEIGHT: f64 = 0.3;

#[derive(Debug, Clone)]
pub struct RoutingDecision {
    pub provider_id: String,
    pub score: f64,
    pub is_handoff: bool,
    pub rationale: String,
}

/// Quota-aware, affinity-aware router with automatic multi-account load balancing,
/// sticky handoff penalty, and cooldown tracking.
#[derive(Debug, Clone)]
pub struct QuotaRouter {
    slots: BTreeMap<String, ProviderSlot>,
    routing: RoutingConfig,
}

impl QuotaRouter {
    pub fn new(routing: RoutingConfig) -> Self {
        Self {
            slots: BTreeMap::new(),
            routing,
        }
    }

    pub fn register(
        &mut self,
        id: impl Into<String>,
        config: ProviderConfig,
        capabilities: AdapterCapabilities,
    ) {
        let id = id.into();
        let initial_state = if config.enabled {
            ProviderState::Ready
        } else {
            ProviderState::Disabled {
                reason: "disabled in config".to_string(),
            }
        };
        self.slots.insert(
            id.clone(),
            ProviderSlot {
                id,
                config,
                capabilities,
                state: initial_state,
                turns_completed: 0,
                quota_hits: 0,
                last_assigned_at: None,
                active: 0,
                external: 0,
            },
        );
    }

    /// Re-enables any provider whose cooldown timer has expired.
    pub fn refresh_cooldowns(&mut self, now: DateTime<Utc>) {
        for slot in self.slots.values_mut() {
            if let ProviderState::Cooldown { until, .. } = &slot.state {
                if now >= *until {
                    slot.state = ProviderState::Ready;
                }
            }
        }
    }

    /// Aplica un cooldown conocido desde fuera del proceso (registro global de cuentas o
    /// presupuesto propio agotado). No revive un proveedor deshabilitado ni acorta un cooldown.
    pub fn apply_cooldown(
        &mut self,
        provider_id: &str,
        until: DateTime<Utc>,
        scope: QuotaScope,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) {
        let Some(slot) = self.slots.get_mut(provider_id) else {
            return;
        };
        if until <= now {
            return;
        }
        match &slot.state {
            ProviderState::Disabled { .. } | ProviderState::Busy { .. } => {}
            ProviderState::Cooldown { until: cur, .. } if *cur >= until => {}
            _ => {
                slot.state = ProviderState::Cooldown {
                    until,
                    scope,
                    reason: reason.into(),
                };
            }
        }
    }

    /// Alguna cuenta que podría hacer la tarea está llena (no en cooldown ni deshabilitada):
    /// conviene esperar a que se libere en vez de dar la tarea por bloqueada.
    pub fn any_full(&self, exclude_provider: Option<&str>) -> bool {
        self.slots.values().any(|s| {
            Some(s.id.as_str()) != exclude_provider
                && matches!(
                    s.state,
                    ProviderState::Ready
                        | ProviderState::Busy { .. }
                        | ProviderState::Degraded { .. }
                )
                && !s.has_room()
        })
    }

    pub fn routing(&self) -> &RoutingConfig {
        &self.routing
    }

    pub fn slot(&self, provider_id: &str) -> Option<&ProviderSlot> {
        self.slots.get(provider_id)
    }

    pub fn slots(&self) -> impl Iterator<Item = &ProviderSlot> {
        self.slots.values()
    }

    pub fn mark_busy(&mut self, provider_id: &str, task_id: impl Into<String>, now: DateTime<Utc>) {
        if let Some(slot) = self.slots.get_mut(provider_id) {
            slot.active += 1;
            slot.state = ProviderState::Busy {
                task_id: task_id.into(),
                since: now,
            };
            slot.last_assigned_at = Some(now);
        }
    }

    /// Tareas de otros procesos que usan cada cuenta, por id de proveedor.
    pub fn set_external_load(&mut self, provider_id: &str, external: usize) {
        if let Some(slot) = self.slots.get_mut(provider_id) {
            slot.external = external;
        }
    }

    /// Termina una tarea en la cuenta: queda Busy mientras le queden otras de este proceso.
    fn finish_one(slot: &mut ProviderSlot) {
        slot.active = slot.active.saturating_sub(1);
        if slot.active == 0 && matches!(slot.state, ProviderState::Busy { .. }) {
            slot.state = ProviderState::Ready;
        }
    }

    pub fn mark_turn_success(&mut self, provider_id: &str) {
        if let Some(slot) = self.slots.get_mut(provider_id) {
            slot.turns_completed += 1;
            // Un turno que respondió saca a la cuenta de Degraded.
            if matches!(slot.state, ProviderState::Degraded { .. }) {
                slot.state = ProviderState::Ready;
            }
            Self::finish_one(slot);
        }
    }

    /// Libera un proveedor reservado sin contar un turno (p. ej. no era apto para la tarea).
    pub fn release_without_turn(&mut self, provider_id: &str) {
        if let Some(slot) = self.slots.get_mut(provider_id) {
            Self::finish_one(slot);
        }
    }

    pub fn record_error(&mut self, provider_id: &str, err: &AdapterError, now: DateTime<Utc>) {
        let Some(slot) = self.slots.get_mut(provider_id) else {
            return;
        };
        Self::finish_one(slot);
        match err {
            AdapterError::QuotaExceeded {
                retry_after,
                scope,
                message,
            } => {
                slot.quota_hits += 1;
                // Un problema de facturación no se arregla solo en minutos (VM-030).
                let until = retry_after.unwrap_or_else(|| match scope {
                    QuotaScope::Billing => now + Duration::hours(BILLING_COOLDOWN_HOURS),
                    _ => now + Duration::minutes(slot.config.default_cooldown_minutes as i64),
                });
                slot.state = ProviderState::Cooldown {
                    until,
                    scope: *scope,
                    reason: message.clone(),
                };
            }
            AdapterError::AuthExpired { message } => {
                slot.state = ProviderState::Disabled {
                    reason: format!("auth expired: {message}"),
                };
            }
            AdapterError::TransientNetworkError { message } | AdapterError::Stalled { message } => {
                let prev = match &slot.state {
                    ProviderState::Degraded {
                        consecutive_failures,
                        ..
                    } => *consecutive_failures,
                    _ => 0,
                };
                if prev + 1 >= 3 {
                    slot.state = ProviderState::Cooldown {
                        until: now + Duration::minutes(2),
                        scope: QuotaScope::PerMinute,
                        reason: format!("repeated transient errors: {message}"),
                    };
                } else {
                    slot.state = ProviderState::Degraded {
                        consecutive_failures: prev + 1,
                        last_error: message.clone(),
                    };
                }
            }
            // Caído o sin binario: se aparta un rato (un servidor local puede levantarse) en vez
            // de deshabilitarlo para siempre en este proceso.
            AdapterError::Unavailable { message } => {
                slot.state = ProviderState::Cooldown {
                    until: now
                        + Duration::minutes(slot.config.default_cooldown_minutes.max(5) as i64),
                    scope: QuotaScope::Unknown,
                    reason: format!("no disponible: {message}"),
                };
            }
            _ => {
                if slot.active == 0 {
                    slot.state = ProviderState::Ready;
                }
            }
        }
    }

    /// Selects the highest-scoring Ready (or recoverable Degraded) provider for a task.
    /// In `RoutingStrategy::Balanced` mode, new tasks automatically rotate across accounts
    /// with fewer completed turns / least-recent usage while keeping multi-turn tasks sticky.
    pub fn select_for_task(
        &mut self,
        task: &TaskRecord,
        now: DateTime<Utc>,
        exclude_provider: Option<&str>,
    ) -> Option<RoutingDecision> {
        self.refresh_cooldowns(now);

        let is_new_task = task.last_provider.is_none();
        let min_turns = self
            .slots
            .values()
            .filter(|s| {
                Some(s.id.as_str()) != exclude_provider
                    && matches!(
                        s.state,
                        ProviderState::Ready
                            | ProviderState::Busy { .. }
                            | ProviderState::Degraded { .. }
                    )
                    && s.has_room()
            })
            .map(|s| s.turns_completed)
            .min()
            .unwrap_or(0);

        let mut best: Option<(RoutingDecision, u64, Option<DateTime<Utc>>)> = None;

        for slot in self.slots.values() {
            if Some(slot.id.as_str()) == exclude_provider {
                continue;
            }
            let degraded_penalty = match &slot.state {
                ProviderState::Ready | ProviderState::Busy { .. } => 0.0,
                ProviderState::Degraded { .. } => 0.25,
                ProviderState::Cooldown { .. } | ProviderState::Disabled { .. } => continue,
            };
            if !slot.has_room() {
                continue;
            }
            // Una cuenta ociosa gana a otra que ya trabaja: así se usa todo el «ancho de banda».
            let load_penalty = LOAD_WEIGHT * slot.load() as f64 / slot.config.capacity() as f64;

            let role_affinity = role_affinity_score(&slot.config.roles, task.spec.role);
            let context_fit = context_fit_score(
                slot.capabilities.context_window_tokens,
                task.spec.estimated_context_tokens,
            );
            let headroom =
                (slot.config.priority as f64 / 10.0) / (1.0 + (slot.quota_hits as f64 * 0.25));

            let is_handoff = match task.last_provider.as_deref() {
                Some(prev) => prev != slot.id,
                None => false,
            };
            let handoff_penalty = if is_handoff {
                self.routing.handoff_penalty
            } else {
                0.0
            };

            // Automatic load-balancing penalty for NEW tasks when Balanced strategy is active:
            // softly shifts load toward accounts that have done fewer turns so quotas stay even.
            let balance_penalty =
                if self.routing.strategy == RoutingStrategy::Balanced && is_new_task {
                    let extra_turns = slot.turns_completed.saturating_sub(min_turns) as f64;
                    // Smooth bounded curve: 0 -> 0.0, 1 extra turn -> 0.5*w, 2 -> 0.67*w, capped at w.
                    self.routing.load_balance_weight * (extra_turns / (extra_turns + 1.0))
                } else {
                    0.0
                };

            // Ruteo por costo: lo gratis gana en tareas simples; en tareas complejas pesa poco
            // el costo y además se penaliza a las cuentas gratis/locales (menos capaces).
            let (cost_penalty, capability_penalty) =
                if self.routing.strategy == RoutingStrategy::CheapestCapable {
                    let scale = match task.spec.complexity {
                        Some(Complexity::Low) => 1.0,
                        Some(Complexity::Medium) | None => 0.6,
                        Some(Complexity::High) => 0.15,
                    };
                    let cap = if task.spec.complexity == Some(Complexity::High)
                        && slot.config.tier().is_free()
                    {
                        0.35
                    } else {
                        0.0
                    };
                    (
                        self.routing.cost_factor * slot.config.effective_cost() * scale,
                        cap,
                    )
                } else {
                    (0.0, 0.0)
                };

            let score = (0.40 * role_affinity) + (0.20 * context_fit) + (0.40 * headroom)
                - handoff_penalty
                - balance_penalty
                - degraded_penalty
                - load_penalty
                - cost_penalty
                - capability_penalty;

            let rationale = format!(
                "score={score:.2} role={role_affinity:.2} ctx={context_fit:.2} headroom={headroom:.2} tier={} cost_pen={cost_penalty:.2} cap_pen={capability_penalty:.2} bal_pen={balance_penalty:.2} load_pen={load_penalty:.2} handoff_pen={handoff_penalty:.2}",
                slot.config.tier().as_str()
            );

            let replace = match &best {
                None => true,
                Some((curr, curr_turns, curr_lru)) => {
                    if (score - curr.score).abs() > 1e-9 {
                        score > curr.score
                    } else if self.routing.strategy == RoutingStrategy::Balanced && is_new_task {
                        // Tie-break by fewest turns completed, then least-recently-used, then ID.
                        (
                            slot.turns_completed,
                            slot.last_assigned_at,
                            slot.id.as_str(),
                        ) < (*curr_turns, *curr_lru, curr.provider_id.as_str())
                    } else {
                        slot.id < curr.provider_id
                    }
                }
            };

            if replace {
                best = Some((
                    RoutingDecision {
                        provider_id: slot.id.clone(),
                        score,
                        is_handoff,
                        rationale,
                    },
                    slot.turns_completed,
                    slot.last_assigned_at,
                ));
            }
        }

        best.map(|(d, _, _)| d)
    }
}

fn role_affinity_score(roles: &[AgentRole], needed: AgentRole) -> f64 {
    if roles.is_empty() {
        return 0.5;
    }
    if let Some(pos) = roles.iter().position(|r| *r == needed) {
        (1.0 - (pos as f64 * 0.08)).max(0.6)
    } else {
        0.2
    }
}

fn context_fit_score(window: u32, needed: u32) -> f64 {
    if window == 0 || needed == 0 {
        return 1.0;
    }
    if window >= needed * 2 {
        1.0
    } else if window >= needed {
        0.75
    } else {
        0.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use vaimaca_protocol::{ProviderKind, TaskSpec};

    fn make_provider(kind: ProviderKind, roles: Vec<AgentRole>, priority: u8) -> ProviderConfig {
        ProviderConfig {
            kind,
            enabled: true,
            command: None,
            base_url: None,
            api_key_env: None,
            model: None,
            effort: None,
            roles,
            priority,
            default_cooldown_minutes: 15,
            profile_dir: None,
            extra_args: vec![],
            env: BTreeMap::new(),
            ..Default::default()
        }
    }

    /// Claude (prioridad 10, capacidad 2) y agy (prioridad 9, capacidad 1), como en el proyecto.
    fn claude_y_agy() -> QuotaRouter {
        let mut r = QuotaRouter::new(RoutingConfig {
            strategy: RoutingStrategy::Priority,
            ..Default::default()
        });
        let roles = vec![AgentRole::Implementer, AgentRole::Reviewer];
        let mut claude = make_provider(ProviderKind::ClaudeCodeCli, roles.clone(), 10);
        claude.max_concurrent = Some(2);
        let mut agy = make_provider(ProviderKind::ClaudeCodeCli, roles, 9);
        agy.max_concurrent = Some(1);
        r.register("claude", claude, AdapterCapabilities::default());
        r.register("agy", agy, AdapterCapabilities::default());
        r
    }

    #[test]
    fn la_cuenta_ociosa_gana_y_se_respeta_la_capacidad() {
        let mut r = claude_y_agy();
        let now = Utc::now();
        let pick = |r: &mut QuotaRouter, id: &str| {
            let d = r
                .select_for_task(&make_task(id), now, None)
                .map(|d| d.provider_id);
            if let Some(p) = &d {
                r.mark_busy(p, id, now);
            }
            d
        };
        // 1.ª a Claude (mayor prioridad); 2.ª a agy, que está ociosa; 3.ª vuelve a Claude.
        assert_eq!(pick(&mut r, "t1").as_deref(), Some("claude"));
        assert_eq!(pick(&mut r, "t2").as_deref(), Some("agy"));
        assert_eq!(pick(&mut r, "t3").as_deref(), Some("claude"));
        // Llenas las dos: no hay cuenta, pero conviene esperar (no está en cooldown).
        assert_eq!(pick(&mut r, "t4"), None);
        assert!(r.any_full(None));
        // Al terminar una de Claude vuelve a haber lugar y sigue Busy por la otra.
        r.mark_turn_success("claude");
        assert!(matches!(
            r.slot("claude").unwrap().state,
            ProviderState::Busy { .. }
        ));
        assert_eq!(pick(&mut r, "t4").as_deref(), Some("claude"));
    }

    #[test]
    fn la_carga_de_otros_procesos_cuenta() {
        let mut r = claude_y_agy();
        let now = Utc::now();
        // Otro `vaimaca run` ya usa Claude: la tarea nueva va a agy aunque Claude tenga lugar.
        r.set_external_load("claude", 1);
        assert_eq!(
            r.select_for_task(&make_task("t1"), now, None)
                .map(|d| d.provider_id)
                .as_deref(),
            Some("agy")
        );
        // Con Claude lleno por fuera y agy ocupada, no hay cuenta.
        r.set_external_load("claude", 2);
        r.mark_busy("agy", "t1", now);
        assert!(r.select_for_task(&make_task("t2"), now, None).is_none());
        assert!(r.any_full(None));
    }

    #[test]
    fn en_cooldown_no_se_espera() {
        let mut r = claude_y_agy();
        let now = Utc::now();
        for id in ["claude", "agy"] {
            r.apply_cooldown(
                id,
                now + Duration::minutes(30),
                QuotaScope::Window,
                "límite",
                now,
            );
        }
        assert!(r.select_for_task(&make_task("t1"), now, None).is_none());
        assert!(
            !r.any_full(None),
            "en cooldown la tarea se bloquea, no espera"
        );
    }

    #[test]
    fn la_capacidad_sale_del_plan_si_no_se_fija() {
        let mut p = make_provider(ProviderKind::ClaudeCodeCli, vec![], 5);
        assert_eq!(p.capacity(), 2, "sin tier = pro");
        p.tier = Some(vaimaca_protocol::ProviderTier::Max);
        assert_eq!(p.capacity(), 3);
        p.tier = Some(vaimaca_protocol::ProviderTier::Free);
        assert_eq!(p.capacity(), 1);
        p.max_concurrent = Some(4);
        assert_eq!(p.capacity(), 4);
    }

    fn make_task(id: &str) -> TaskRecord {
        TaskRecord::new(TaskSpec {
            id: id.into(),
            title: id.into(),
            goal: id.into(),
            role: AgentRole::Implementer,
            depends_on: vec![],
            owned_paths: vec![],
            acceptance_criteria: vec![],
            estimated_context_tokens: 20_000,
            agent_name: None,
            agent_instructions: None,
            ..Default::default()
        })
    }

    #[test]
    fn prefers_sticky_provider_until_quota_hit_then_fails_over() {
        let mut router = QuotaRouter::new(RoutingConfig::default());
        router.register(
            "claude_pro",
            make_provider(
                ProviderKind::ClaudeCodeCli,
                vec![AgentRole::Implementer, AgentRole::Architect],
                10,
            ),
            AdapterCapabilities::default(),
        );
        router.register(
            "agy_pro",
            make_provider(
                ProviderKind::AgyCli,
                vec![AgentRole::Explorer, AgentRole::Implementer],
                9,
            ),
            AdapterCapabilities::default(),
        );

        let now = Utc::now();
        let mut task = make_task("task-01");

        let first = router.select_for_task(&task, now, None).unwrap();
        assert_eq!(first.provider_id, "claude_pro");
        assert!(!first.is_handoff);

        task.last_provider = Some("claude_pro".into());
        router.record_error(
            "claude_pro",
            &AdapterError::QuotaExceeded {
                retry_after: Some(now + Duration::minutes(30)),
                scope: QuotaScope::Window,
                message: "5-hour usage limit reached".into(),
            },
            now,
        );

        let second = router.select_for_task(&task, now, None).unwrap();
        assert_eq!(second.provider_id, "agy_pro");
        assert!(second.is_handoff);

        let later = now + Duration::minutes(31);
        router.refresh_cooldowns(later);
        assert!(matches!(
            router.slot("claude_pro").unwrap().state,
            ProviderState::Ready
        ));
    }

    #[test]
    fn billing_error_without_retry_after_gets_long_cooldown() {
        let mut router = QuotaRouter::new(RoutingConfig::default());
        router.register(
            "muse_cli",
            make_provider(ProviderKind::AgyCli, vec![AgentRole::Implementer], 5),
            AdapterCapabilities::default(),
        );
        let now = Utc::now();
        router.record_error(
            "muse_cli",
            &AdapterError::QuotaExceeded {
                retry_after: None,
                scope: QuotaScope::Billing,
                message: "API error 402 Billing Issue".into(),
            },
            now,
        );
        match &router.slot("muse_cli").unwrap().state {
            ProviderState::Cooldown { until, .. } => assert!(*until >= now + Duration::hours(6)),
            other => panic!("unexpected state: {other:?}"),
        }
    }

    #[test]
    fn balanced_strategy_alternates_equal_accounts_across_new_tasks_while_staying_sticky() {
        let mut router = QuotaRouter::new(RoutingConfig::default());
        router.register(
            "agy_cli",
            make_provider(
                ProviderKind::AgyCli,
                vec![AgentRole::Explorer, AgentRole::Implementer],
                10,
            ),
            AdapterCapabilities::default(),
        );
        router.register(
            "claude_code_cli",
            make_provider(
                ProviderKind::ClaudeCodeCli,
                vec![AgentRole::Architect, AgentRole::Implementer],
                10,
            ),
            AdapterCapabilities::default(),
        );

        let t0 = Utc::now();

        // Task 1 -> agy_cli
        let mut task1 = make_task("t1");
        let d1 = router.select_for_task(&task1, t0, None).unwrap();
        assert_eq!(d1.provider_id, "agy_cli");
        router.mark_busy(&d1.provider_id, "t1", t0);
        router.mark_turn_success(&d1.provider_id);

        // Turn 2 of SAME task1 -> stays sticky on agy_cli!
        task1.last_provider = Some("agy_cli".into());
        let d1_turn2 = router
            .select_for_task(&task1, t0 + Duration::seconds(5), None)
            .unwrap();
        assert_eq!(d1_turn2.provider_id, "agy_cli");
        assert!(!d1_turn2.is_handoff);

        // New Task 2 -> automatically balances to claude_code_cli!
        let task2 = make_task("t2");
        let d2 = router
            .select_for_task(&task2, t0 + Duration::seconds(10), None)
            .unwrap();
        assert_eq!(d2.provider_id, "claude_code_cli");
        router.mark_busy(&d2.provider_id, "t2", t0 + Duration::seconds(10));
        router.mark_turn_success(&d2.provider_id);

        // New Task 3 (both have 1 turn now, agy_cli is LRU) -> rotates back to agy_cli!
        let task3 = make_task("t3");
        let d3 = router
            .select_for_task(&task3, t0 + Duration::seconds(20), None)
            .unwrap();
        assert_eq!(d3.provider_id, "agy_cli");
    }

    #[test]
    fn cheapest_capable_prefers_free_for_simple_and_pro_for_complex() {
        use vaimaca_protocol::ProviderTier;
        let mut router = QuotaRouter::new(RoutingConfig {
            strategy: RoutingStrategy::CheapestCapable,
            ..Default::default()
        });
        let mut pro = make_provider(
            ProviderKind::ClaudeCodeCli,
            vec![AgentRole::Implementer],
            10,
        );
        pro.tier = Some(ProviderTier::Pro);
        let mut free = make_provider(
            ProviderKind::OpenaiCompatibleApi,
            vec![AgentRole::Implementer],
            8,
        );
        free.tier = Some(ProviderTier::Free);
        router.register("claude", pro, AdapterCapabilities::default());
        router.register("groq", free, AdapterCapabilities::default());

        let mut simple = make_task("simple");
        simple.spec.complexity = Some(Complexity::Low);
        let d = router.select_for_task(&simple, Utc::now(), None).unwrap();
        assert_eq!(d.provider_id, "groq", "{}", d.rationale);

        let mut hard = make_task("hard");
        hard.spec.complexity = Some(Complexity::High);
        let d = router.select_for_task(&hard, Utc::now(), None).unwrap();
        assert_eq!(d.provider_id, "claude", "{}", d.rationale);
    }

    #[test]
    fn external_cooldown_blocks_selection_until_expiry() {
        let mut router = QuotaRouter::new(RoutingConfig::default());
        router.register(
            "claude",
            make_provider(
                ProviderKind::ClaudeCodeCli,
                vec![AgentRole::Implementer],
                10,
            ),
            AdapterCapabilities::default(),
        );
        let now = Utc::now();
        router.apply_cooldown(
            "claude",
            now + Duration::hours(1),
            QuotaScope::Window,
            "ledger",
            now,
        );
        let t = make_task("t");
        assert!(router.select_for_task(&t, now, None).is_none());
        assert!(router
            .select_for_task(&t, now + Duration::hours(2), None)
            .is_some());
    }
}
