use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use pumpkin_plugin_api::{
    Context, Entity, Plugin, PluginMetadata, Server,
    events::{
        EntityDamageEvent, EventHandler, EventPriority, EventRef, InventoryCloseEvent,
        PlayerAnimationEvent, PlayerChangeWorldEvent, PlayerDeathEvent, PlayerDropItemEvent,
        PlayerInteractEvent, PlayerItemBreakEvent, PlayerItemConsumeEvent, PlayerJoinEvent,
        PlayerLeaveEvent, PlayerRespawnEvent, PlayerSwapHandsEvent, PlayerTeleportEvent,
    },
    player::Player,
    scheduler,
    wit::pumpkin::plugin::{
        common::{BlockPos, EntityPose},
        damage_types::DamageType,
        entity_types::EntityType,
        event::InteractAction,
    },
};
use tracing::info;

const POSE_CHECK_TICKS: u64 = 10; // a cada 0.5s
const CLEANUP_INTERVAL_TICKS: u64 = 100; // a cada 5s
const WIND_CHARGE_WINDOW_TICKS: i32 = 120; // 6s após usar Wind Charge

// Limites do otimizador de entidades (protegendo drops recentes!)
const NORMAL_ITEM_CAP: usize = 300;
const HIGH_LOAD_ITEM_CAP: usize = 120;
const ITEM_PROTECTED_AGE_TICKS: i32 = 600; // protege itens com menos de 30s

const NORMAL_XP_CAP: usize = 120;
const HIGH_LOAD_XP_CAP: usize = 60;
const XP_PROTECTED_AGE_TICKS: i32 = 200; // protege orbes com menos de 10s

const HIGH_MSPT_THRESHOLD: f64 = 45.0;

static POSE_TASK_ID: Mutex<Option<u32>> = Mutex::new(None);
static CLEANUP_TASK_ID: Mutex<Option<u32>> = Mutex::new(None);

#[derive(Clone, Copy)]
struct WindChargeLaunch {
    tick: i32,
    launch_y: f64,
}

struct FixState {
    wind_launches: HashMap<String, WindChargeLaunch>,
    last_bedrock_swing_tick: HashMap<String, i32>,
}

fn state() -> &'static Mutex<FixState> {
    static STATE: OnceLock<Mutex<FixState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(FixState {
            wind_launches: HashMap::new(),
            last_bedrock_swing_tick: HashMap::new(),
        })
    })
}

fn pending_syncs() -> &'static Mutex<HashSet<String>> {
    static PENDING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashSet::new()))
}

fn clear_player_state(player: &Player) {
    let key = player.get_name().to_lowercase();
    {
        let mut st = state().lock().unwrap();
        st.wind_launches.remove(&key);
        st.last_bedrock_swing_tick.remove(&key);
    }
    pending_syncs().lock().unwrap().remove(&key);
}

// ==========================================
// 1. CORREÇÃO DE POSE PRESA (BEDROCK / JAVA)
// ==========================================

async fn fix_stuck_swimming_pose(player: &Player) {
    let entity = player.as_entity();
    if entity.is_dead() || entity.is_in_water() || entity.is_fall_flying() {
        return;
    }
    if entity.get_pose() != EntityPose::Swimming {
        return;
    }

    let (x, y, z) = entity.get_position();
    let world = entity.get_world();
    let bx = x.floor() as i32;
    let by = y.floor() as i32;
    let bz = z.floor() as i32;

    let feet = world.get_block_state(BlockPos { x: bx, y: by, z: bz });
    let head = world.get_block_state(BlockPos {
        x: bx,
        y: by + 1,
        z: bz,
    });

    // Só força ficar em pé fora de líquidos e quando a cabeça está livre
    // (não interrompe players rastejando em túneis de 1 bloco)
    if !feet.is_liquid && !head.is_liquid && !head.is_solid {
        entity.set_swimming(false).await;
        entity.set_pose(EntityPose::Standing).await;
    }
}

// ==========================================
// 2. RESSINCRONIZAÇÃO DE INVENTÁRIO / ESTADO
// ==========================================

fn schedule_bedrock_sync(player: &Player, also_health_and_pose: bool) {
    if !also_health_and_pose && player.as_bedrock().is_none() {
        return;
    }

    let name = player.get_name();
    let key = name.to_lowercase();
    {
        let mut pending = pending_syncs().lock().unwrap();
        if !pending.insert(key.clone()) {
            return;
        }
    }

    scheduler::schedule_delayed_task(1, move |server| async move {
        {
            pending_syncs().lock().unwrap().remove(&key);
        }
        if let Some(p) = server.get_player_by_name(&name) {
            p.get_inventory().sync();
            if also_health_and_pose {
                p.send_health();
                fix_stuck_swimming_pose(&p).await;
            }
        }
    });
}

// ==========================================
// 3. OTIMIZADOR DE ENTIDADES / ANTI-LAG
// ==========================================

fn run_entity_optimizer(server: &Server) {
    if server.get_player_count() == 0 {
        return;
    }

    let mspt = server.get_mspt();
    let high_load = mspt > HIGH_MSPT_THRESHOLD;
    let item_cap = if high_load {
        HIGH_LOAD_ITEM_CAP
    } else {
        NORMAL_ITEM_CAP
    };
    let xp_cap = if high_load {
        HIGH_LOAD_XP_CAP
    } else {
        NORMAL_XP_CAP
    };
    let arrow_max_age = if high_load { 600 } else { 1200 };

    let mut total_cleaned = 0usize;

    for world in server.get_all_worlds() {
        let mut items: Vec<(i32, Entity)> = Vec::new();
        let mut xp_orbs: Vec<(i32, Entity)> = Vec::new();

        for entity in world.get_entities() {
            let etype = entity.get_type();
            let age = entity.get_ticks_lived();

            match etype {
                EntityType::Item => items.push((age, entity)),
                EntityType::ExperienceOrb => xp_orbs.push((age, entity)),
                EntityType::Arrow | EntityType::SpectralArrow => {
                    if age >= arrow_max_age {
                        entity.remove();
                        total_cleaned += 1;
                    }
                }
                EntityType::Snowball
                | EntityType::Egg
                | EntityType::SmallFireball
                | EntityType::Fireball
                | EntityType::DragonFireball
                | EntityType::WitherSkull
                | EntityType::LlamaSpit
                | EntityType::WindCharge
                | EntityType::BreezeWindCharge => {
                    if age >= 400 {
                        entity.remove();
                        total_cleaned += 1;
                    }
                }
                EntityType::AreaEffectCloud => {
                    if age >= 600 {
                        entity.remove();
                        total_cleaned += 1;
                    }
                }
                _ => {}
            }
        }

        if items.len() > item_cap {
            let mut excess = items.len() - item_cap;
            items.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            for (age, item_ent) in items {
                if excess == 0 || age < ITEM_PROTECTED_AGE_TICKS {
                    break;
                }
                item_ent.remove();
                total_cleaned += 1;
                excess -= 1;
            }
        }

        if xp_orbs.len() > xp_cap {
            let mut excess = xp_orbs.len() - xp_cap;
            xp_orbs.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            for (age, orb_ent) in xp_orbs {
                if excess == 0 || age < XP_PROTECTED_AGE_TICKS {
                    break;
                }
                orb_ent.remove();
                total_cleaned += 1;
                excess -= 1;
            }
        }
    }

    if total_cleaned >= 20 {
        info!(
            "PumpkinOptimizerFixes: {} entidades antigas/travadas removidas (MSPT: {:.1}).",
            total_cleaned, mspt
        );
    }
}

// ==========================================
// HANDLERS DE EVENTOS
// ==========================================

struct JoinHandler;
impl EventHandler<PlayerJoinEvent> for JoinHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerJoinEvent>) {
        if let Ok(ev) = event.get() {
            fix_stuck_swimming_pose(&ev.player).await;
            schedule_bedrock_sync(&ev.player, true);
        }
    }
}

struct LeaveHandler;
impl EventHandler<PlayerLeaveEvent> for LeaveHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerLeaveEvent>) {
        if let Ok(ev) = event.get() {
            clear_player_state(&ev.player);
        }
    }
}

struct DeathHandler;
impl EventHandler<PlayerDeathEvent> for DeathHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerDeathEvent>) {
        if let Ok(ev) = event.get() {
            clear_player_state(&ev.player);
        }
    }
}

struct RespawnHandler;
impl EventHandler<PlayerRespawnEvent> for RespawnHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerRespawnEvent>) {
        if let Ok(ev) = event.get() {
            clear_player_state(&ev.player);
            let ent = ev.player.as_entity();
            ent.set_fall_distance(0.0);
            ent.set_fire_ticks(0);
            ev.player.set_freeze_ticks(0);
            schedule_bedrock_sync(&ev.player, true);
        }
    }
}

struct ChangeWorldHandler;
impl EventHandler<PlayerChangeWorldEvent> for ChangeWorldHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerChangeWorldEvent>) {
        if let Ok(ev) = event.get() {
            ev.player.as_entity().set_fall_distance(0.0);
            schedule_bedrock_sync(&ev.player, true);
        }
    }
}

struct TeleportHandler;
impl EventHandler<PlayerTeleportEvent> for TeleportHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerTeleportEvent>) {
        if let Ok(ev) = event.get() {
            let (fx, fy, fz) = ev.from_position;
            let (tx, ty, tz) = ev.to_position;
            let dist_sq = (tx - fx).powi(2) + (ty - fy).powi(2) + (tz - fz).powi(2);
            if dist_sq >= 16.0 {
                ev.player.as_entity().set_fall_distance(0.0);
                schedule_bedrock_sync(&ev.player, true);
            }
        }
    }
}

struct ItemConsumeHandler;
impl EventHandler<PlayerItemConsumeEvent> for ItemConsumeHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerItemConsumeEvent>) {
        if let Ok(ev) = event.get() {
            schedule_bedrock_sync(&ev.player, false);
        }
    }
}

struct DropItemHandler;
impl EventHandler<PlayerDropItemEvent> for DropItemHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerDropItemEvent>) {
        if let Ok(ev) = event.get() {
            schedule_bedrock_sync(&ev.player, false);
        }
    }
}

struct ItemBreakHandler;
impl EventHandler<PlayerItemBreakEvent> for ItemBreakHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerItemBreakEvent>) {
        if let Ok(ev) = event.get() {
            schedule_bedrock_sync(&ev.player, false);
        }
    }
}

struct SwapHandsHandler;
impl EventHandler<PlayerSwapHandsEvent> for SwapHandsHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, PlayerSwapHandsEvent>) {
        if let Ok(ev) = event.get() {
            schedule_bedrock_sync(&ev.player, false);
        }
    }
}

struct InventoryCloseHandler;
impl EventHandler<InventoryCloseEvent> for InventoryCloseHandler {
    async fn handle(&self, _server: Server, event: EventRef<'_, InventoryCloseEvent>) {
        if let Ok(ev) = event.get() {
            schedule_bedrock_sync(&ev.player, false);
        }
    }
}

struct InteractHandler;
impl EventHandler<PlayerInteractEvent> for InteractHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerInteractEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };
        if !matches!(
            ev.action,
            InteractAction::RightClickAir | InteractAction::RightClickBlock
        ) {
            return;
        }
        let Some(item) = ev.player.get_inventory().get_item_in_hand(ev.hand) else {
            return;
        };
        let key = item.get_registry_key().await;
        let clean = key.strip_prefix("minecraft:").unwrap_or(&key);
        if clean.eq_ignore_ascii_case("wind_charge") {
            let now_tick = server.get_tick_info().tick_count;
            let launch_y = ev.player.get_position().1;
            let name_key = ev.player.get_name().to_lowercase();
            state().lock().unwrap().wind_launches.insert(
                name_key,
                WindChargeLaunch {
                    tick: now_tick,
                    launch_y,
                },
            );
        }
    }
}

struct EntityDamageHandler;
impl EventHandler<EntityDamageEvent> for EntityDamageHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, EntityDamageEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };

        // Protege contra dano corrompido (NaN / negativo / infinito)
        if !ev.damage.is_finite() || ev.damage < 0.0 {
            let _ = event.update(|e| e.cancelled = true);
            return;
        }

        if ev.damage_type != DamageType::Fall {
            return;
        }

        let Some(player) = server
            .get_all_players()
            .into_iter()
            .find(|p| p.as_entity().get_id() as i32 == ev.entity_id)
        else {
            return;
        };

        let name_key = player.get_name().to_lowercase();
        let now_tick = server.get_tick_info().tick_count;

        let should_cancel = {
            let mut st = state().lock().unwrap();
            if let Some(launch) = st.wind_launches.get(&name_key).copied() {
                let within_time = now_tick.wrapping_sub(launch.tick) <= WIND_CHARGE_WINDOW_TICKS;
                if !within_time {
                    st.wind_launches.remove(&name_key);
                    false
                } else if player.get_position().1 >= launch.launch_y - 1.5 {
                    st.wind_launches.remove(&name_key);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        if should_cancel {
            player.as_entity().set_fall_distance(0.0);
            let _ = event.update(|e| {
                e.cancelled = true;
            });
        }
    }
}

struct AnimationHandler;
impl EventHandler<PlayerAnimationEvent> for AnimationHandler {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerAnimationEvent>) {
        let Ok(ev) = event.get() else {
            return;
        };
        if ev.player.as_bedrock().is_none() {
            return;
        }

        let name_key = ev.player.get_name().to_lowercase();
        let now_tick = server.get_tick_info().tick_count;

        let is_spam = {
            let mut st = state().lock().unwrap();
            let prev = st.last_bedrock_swing_tick.get(&name_key).copied();
            if let Some(prev_tick) = prev {
                let delta = now_tick.wrapping_sub(prev_tick);
                if (0..2).contains(&delta) {
                    true
                } else {
                    st.last_bedrock_swing_tick.insert(name_key, now_tick);
                    false
                }
            } else {
                st.last_bedrock_swing_tick.insert(name_key, now_tick);
                false
            }
        };

        if is_spam {
            let _ = event.update(|e| {
                e.cancelled = true;
            });
        }
    }
}

// ==========================================
// ENTRYPOINT DO PLUGIN
// ==========================================

struct PumpkinOptimizerFixesPlugin;

impl Plugin for PumpkinOptimizerFixesPlugin {
    fn new() -> Self {
        Self
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "pumpkin-optimizer-fixes".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            authors: vec!["TakiroWD".into()],
            description: "Otimizações automáticas e correções de bugs para Pumpkin 0.3.0.".into(),
            dependencies: Vec::new(),
            permissions: Vec::new(), // Zero permissões WASI -> plug-and-play em hosts como mcsh.gg
        }
    }

    async fn on_load(&self, context: Context) -> pumpkin_plugin_api::Result<()> {
        context.register_event_handler(JoinHandler, EventPriority::Normal, false);
        context.register_event_handler(LeaveHandler, EventPriority::Normal, false);
        context.register_event_handler(DeathHandler, EventPriority::Normal, false);
        context.register_event_handler(RespawnHandler, EventPriority::Normal, false);
        context.register_event_handler(ChangeWorldHandler, EventPriority::Normal, false);
        context.register_event_handler(TeleportHandler, EventPriority::Normal, false);
        context.register_event_handler(ItemConsumeHandler, EventPriority::Normal, false);
        context.register_event_handler(DropItemHandler, EventPriority::Normal, false);
        context.register_event_handler(ItemBreakHandler, EventPriority::Normal, false);
        context.register_event_handler(SwapHandsHandler, EventPriority::Normal, false);
        context.register_event_handler(InventoryCloseHandler, EventPriority::Normal, false);
        context.register_event_handler(InteractHandler, EventPriority::Normal, false);

        // Handlers bloqueantes (podem cancelar eventos inválidos/duplicados)
        context.register_event_handler(EntityDamageHandler, EventPriority::Normal, true);
        context.register_event_handler(AnimationHandler, EventPriority::Normal, true);

        let pose_id = scheduler::schedule_repeating_task(
            POSE_CHECK_TICKS,
            POSE_CHECK_TICKS,
            |server| async move {
                if server.get_player_count() == 0 {
                    return;
                }
                for player in server.get_all_players() {
                    if player.as_bedrock().is_some() || player.as_entity().get_pose() == EntityPose::Swimming {
                        fix_stuck_swimming_pose(&player).await;
                    }
                }
            },
        );
        *POSE_TASK_ID.lock().unwrap() = Some(pose_id);

        let cleanup_id = scheduler::schedule_repeating_task(
            CLEANUP_INTERVAL_TICKS,
            CLEANUP_INTERVAL_TICKS,
            |server| async move {
                run_entity_optimizer(&server);
            },
        );
        *CLEANUP_TASK_ID.lock().unwrap() = Some(cleanup_id);

        info!(
            "PumpkinOptimizerFixes v{} carregado (sem comandos, plug-and-play).",
            env!("CARGO_PKG_VERSION")
        );
        Ok(())
    }

    async fn on_unload(&self, _context: Context) -> pumpkin_plugin_api::Result<()> {
        if let Some(id) = POSE_TASK_ID.lock().unwrap().take() {
            scheduler::cancel_task(id);
        }
        if let Some(id) = CLEANUP_TASK_ID.lock().unwrap().take() {
            scheduler::cancel_task(id);
        }
        Ok(())
    }
}

pumpkin_plugin_api::register_plugin!(PumpkinOptimizerFixesPlugin);
