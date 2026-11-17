// Copyright 2018-2021 System76 <info@system76.com>
//
// SPDX-License-Identifier: GPL-3.0-only

use anyhow::Context;
use std::{
    collections::HashMap,
    fmt::Display,
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    signal::unix::{signal, SignalKind},
    sync::Mutex,
    time::sleep,
};
use zbus::Interface;

use crate::{
    charge_thresholds::{get_charge_profiles, get_charge_thresholds, set_charge_thresholds},
    fan::FanDaemon,
    graphics::{update_initramfs_cmd, Graphics, GraphicsMode, SwitchStage},
    hid_backlight,
    hotplug::{mux, Detect, HotPlugDetect},
    kernel_parameters::{KernelParameter, NmiWatchdog},
    runtime_pm::{runtime_pm_quirks, thunderbolt_hotplug_wakeup},
    Profile, DBUS_NAME, DBUS_PATH,
};

pub mod profiles;

use system76_power_zbus::ChargeProfile;

const THRESHOLD_POLICY: &str = "com.system76.powerdaemon.set-charge-thresholds";
const GRAPHICS_POLICY: &str = "com.system76.powerdaemon.set-graphics";
const NET_HADESS_POWER_PROFILES_DBUS_NAME: &str = "net.hadess.PowerProfiles";
const NET_HADESS_POWER_PROFILES_DBUS_PATH: &str = "/net/hadess/PowerProfiles";
const POWER_PROFILES_DBUS_NAME: &str = "org.freedesktop.UPower.PowerProfiles";
const POWER_PROFILES_DBUS_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";

static CONTINUE: AtomicBool = AtomicBool::new(true);
/// Set by SIGHUP handling; consumed by the main loop to re-apply the profile.
static RELOAD: AtomicBool = AtomicBool::new(false);

async fn signal_handling(
    mut int: tokio::signal::unix::Signal,
    mut hup: tokio::signal::unix::Signal,
    mut term: tokio::signal::unix::Signal,
) {
    loop {
        let sig = tokio::select! {
            _ = int.recv() => "SIGINT",
            _ = hup.recv() => "SIGHUP",
            _ = term.recv() => "SIGTERM",
        };

        log::info!("caught signal: {}", sig);

        match sig {
            "SIGHUP" => {
                crate::config::reload();
                log::info!("configuration reloaded");
                RELOAD.store(true, Ordering::SeqCst);
            }
            _ => {
                CONTINUE.store(false, Ordering::SeqCst);
                break;
            }
        }
    }
}

pub const GRAPHICS_SWITCH_STATUS_PATH: &str = "/run/system76-power/graphics-switch.json";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GraphicsSwitchStatus {
    pub timestamp: u64,
    pub from: String,
    pub to: String,
    pub in_progress: bool,
    pub success: bool,
    pub stage: Option<SwitchStage>,
    pub error: Option<String>,
    pub rolled_back: bool,
    pub dm_restarted: Option<String>,
    /// Set when the switch itself completed but the display manager could not
    /// be started again afterwards (the user is likely left without a session).
    #[serde(default)]
    pub dm_restart_error: Option<String>,
    pub initramfs_success: Option<bool>,
}

fn record_switch_status(status: &GraphicsSwitchStatus) {
    if let Err(e) = (|| -> std::io::Result<()> {
        let dir = std::path::Path::new("/run/system76-power");
        std::fs::create_dir_all(dir)?;
        let json = serde_json::to_string_pretty(status)?;
        let tmp_path = dir.join("graphics-switch.json.tmp");
        let target_path = dir.join("graphics-switch.json");
        std::fs::write(&tmp_path, json)?;
        std::fs::rename(&tmp_path, &target_path)?;
        Ok(())
    })() {
        log::warn!("Could not record switch status: {}", e);
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Parse a graphics mode name from a D-Bus argument, rejecting unknown names
/// before any side effect happens.
fn parse_graphics_mode(vendor: &str) -> zbus::fdo::Result<GraphicsMode> {
    vendor.parse::<GraphicsMode>().map_err(|why| zbus::fdo::Error::InvalidArgs(why.to_string()))
}

/// Requires the D-Bus caller of the message with `header` to be authorized
/// for the polkit `action`.
///
/// The subject is the *caller's* bus name, never this (root) process. Root
/// callers are allowed without asking polkit, so boot-time units keep working
/// before polkit is up. Anything that cannot be verified is denied.
async fn authorize(
    connection: &zbus::Connection,
    header: &zbus::MessageHeader<'_>,
    action: &str,
) -> zbus::fdo::Result<()> {
    let denied = |why: String| zbus::fdo::Error::AccessDenied(why);

    let sender = header
        .sender()
        .ok()
        .flatten()
        .ok_or_else(|| denied("request has no sender".into()))?
        .to_owned();

    let uid = zbus::fdo::DBusProxy::new(connection)
        .await?
        .get_connection_unix_user(sender.into())
        .await?;

    if uid == 0 {
        return Ok(());
    }

    let subject = zbus_polkit::policykit1::Subject::new_for_message_header(header)
        .map_err(|why| denied(format!("could not identify the caller: {}", why)))?;

    let authorized = zbus_polkit::policykit1::AuthorityProxy::new(connection)
        .await
        .map_err(|why| denied(format!("could not connect to polkit: {}", why)))?
        .check_authorization(
            &subject,
            action,
            &HashMap::new(),
            zbus_polkit::policykit1::CheckAuthorizationFlags::AllowUserInteraction.into(),
            "",
        )
        .await
        .map_err(|why| denied(format!("could not check polkit authorization: {}", why)))?
        .is_authorized;

    if authorized {
        Ok(())
    } else {
        Err(denied(format!("not authorized for {}", action)))
    }
}

fn mode_change_busy_error() -> zbus::fdo::Error {
    zbus::fdo::Error::Failed("Graphics switch in progress".into())
}

/// Lock the shared `Graphics`, recovering from a poisoned mutex.
fn lock_recovering(
    graphics: &std::sync::Mutex<Graphics>,
) -> std::sync::MutexGuard<'_, Graphics> {
    graphics.lock().unwrap_or_else(|poisoned| {
        log::warn!("Graphics mutex was poisoned; recovering");
        poisoned.into_inner()
    })
}

/// Holds a busy flag set for as long as it lives; clears it on drop, including
/// when unwinding from a panic.
struct FlagGuard(Arc<AtomicBool>);

impl FlagGuard {
    /// Set `flag` if it is clear. Returns `None` if it was already set.
    fn acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(flag.clone()))
    }
}

impl Drop for FlagGuard {
    fn drop(&mut self) { self.0.store(false, Ordering::SeqCst); }
}

/// Retries of a refresh-rate change that failed because the graphical
/// session was not ready (e.g. at boot, before login or while the compositor
/// starts). Delays double from [`REFRESH_RETRY_BASE`] up to [`REFRESH_RETRY_MAX`].
const REFRESH_RETRY_ATTEMPTS: u32 = 6;
const REFRESH_RETRY_BASE: Duration = Duration::from_secs(2);
const REFRESH_RETRY_MAX: Duration = Duration::from_secs(30);

/// A refresh-rate change waiting for the graphical session.
#[derive(Clone, Copy, Debug)]
struct PendingRefresh {
    hz:       u32,
    attempts: u32,
    next_try: Instant,
}

type RefreshResult = Result<Result<(), crate::errors::DisplayError>, tokio::task::JoinError>;

/// Held while a display tool runs, so display changes apply one at a time and
/// in the order they were decided: a slow, superseded change can never land
/// after a newer one.
///
/// Lock order: the daemon lock, if held at all, is taken first. Nothing may
/// wait for the daemon lock while holding this one.
static DISPLAY_OPS: Mutex<()> = Mutex::const_new(());

/// Runs the (blocking) refresh-rate change off the async runtime.
async fn run_set_refresh_rate(hz: u32) -> RefreshResult {
    let _serialized = DISPLAY_OPS.lock().await;
    tokio::task::spawn_blocking(move || crate::display::set_refresh_rate(hz)).await
}

/// Runs the (blocking) display-mode change off the async runtime.
async fn run_set_display_mode(mode_spec: crate::config::ModeSpec) -> Result<(), String> {
    let _serialized = DISPLAY_OPS.lock().await;
    match tokio::task::spawn_blocking(move || crate::display::set_display_mode(&mode_spec)).await {
        Ok(result) => result.map_err(|why| why.to_string()),
        Err(why) => Err(format!("display mode change panicked: {}", why)),
    }
}

/// Re-applies the refresh rate for new graphical sessions and runs due
/// retries, once per second.
///
/// This talks to tools in the user's session, which that user can stall, so
/// it runs in its own task and the daemon lock is released while a tool runs:
/// fan control never waits on a user's session, and a profile request waits
/// at most for the one (time-limited) tool already running.
async fn display_poll_loop(daemon: Arc<Mutex<PowerDaemon>>) {
    while CONTINUE.load(Ordering::SeqCst) {
        sleep(Duration::from_millis(1000)).await;

        // Every other display change is made by a task holding the daemon
        // lock, so the display lock is free here and taking it under the
        // daemon lock (the documented order) does not wait. From then on, a
        // newer change queues behind this one instead of racing it.
        let (due, serialized) = {
            let mut daemon = daemon.lock().await;
            let Some(due) = daemon.due_refresh() else { continue };
            (due, DISPLAY_OPS.lock().await)
        };

        let result =
            tokio::task::spawn_blocking(move || crate::display::set_refresh_rate(due.hz)).await;
        drop(serialized);

        let mut daemon = daemon.lock().await;
        // Only record the outcome if nothing rescheduled or cancelled this
        // attempt while the lock was released.
        if daemon.pending_refresh.is_some_and(|p| p.hz == due.hz && p.attempts == due.attempts) {
            daemon.record_refresh_result(due.hz, due.attempts, result);
        }
    }
}

struct PowerDaemon {
    initial_set:                 bool,
    /// The last applied profile; `None` until the initial profile is set.
    power_profile:               Option<Profile>,
    /// Profile holds: cookie, profile, reason, application id, and the
    /// unique bus name of the caller that owns the hold.
    held_profiles:               Vec<(u32, &'static str, String, String, String)>,
    profile_ids:                 u32,
    connections:                 Option<(zbus::Connection, zbus::Connection, zbus::Connection)>,
    auto_switch_manual_override: bool,
    /// True once a high-refresh display mode/rate was applied on AC power.
    /// Cleared only when the charger is unplugged (PowerSource::Battery event).
    /// While set, profile switches will not override the display refresh rate.
    ac_display_locked:           bool,
    /// Refresh-rate change to retry once the graphical session is ready.
    pending_refresh:             Option<PendingRefresh>,
    /// Last [`crate::display::session_fingerprint`]; a change means a
    /// compositor (re)started and the profile's refresh rate is re-applied.
    display_session:             Option<u64>,
}

/// What the daemon should do with the profile and refresh rate on a
/// [`crate::power_supply::PowerSource`] event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PowerSourcePlan {
    /// Profile to apply (`None` when `auto_switch` is off or the initial
    /// startup event was suppressed by an early manual override).
    switch_to:         Option<Profile>,
    /// Re-apply the active profile's refresh rate because `ac_display_locked`
    /// just cleared and no profile change is going to apply it.
    reconcile_refresh: bool,
    /// Set `ac_display_locked` once the target profile is active (AC with
    /// profile-based refresh rate).
    lock_ac_display:   bool,
}

impl PowerDaemon {
    fn new(display_session: Option<u64>) -> Self {
        Self {
            initial_set:                 false,
            power_profile:               None,
            held_profiles:               Vec::new(),
            profile_ids:                 0,
            connections:                 None,
            auto_switch_manual_override: false,
            ac_display_locked:           false,
            pending_refresh:             None,
            display_session,
        }
    }

    /// Arms the auto-switch override when a user switches profiles by hand
    /// (not during startup, and not when re-selecting the active profile).
    fn note_manual_switch(&mut self, profile: Profile) {
        if crate::config::current().auto_switch
            && self.initial_set
            && self.power_profile != Some(profile)
        {
            log::info!("manual profile change to {} detected, setting override flag", profile.name());
            self.auto_switch_manual_override = true;
        }
    }

    /// The active profile's refresh rate, if one should be applied now.
    fn profile_refresh_hz(&self) -> Option<u32> {
        self.profile_refresh_hz_with(&crate::config::current())
    }

    fn profile_refresh_hz_with(&self, config: &crate::config::Config) -> Option<u32> {
        let refresh = &config.refresh_rate;
        let profile = self.power_profile?;

        if !refresh.enabled || self.ac_display_locked {
            return None;
        }

        let hz = match profile {
            Profile::Battery => refresh.battery,
            Profile::Balanced => refresh.balanced,
            Profile::Performance => refresh.performance,
        };

        (hz > 0).then_some(hz)
    }

    /// The refresh rate the built-in display should have right now, if the
    /// daemon manages it.
    ///
    /// Normally that is the active profile's rate. While the AC display lock
    /// is held, profile switches do not change the rate, so it stays what the
    /// lock pinned: the Balanced rate, which the AC auto-switch applied (or
    /// tried to, e.g. before anyone had logged in). With AC display modes
    /// enabled, the configured AC mode owns the display instead.
    fn desired_refresh_hz(&self) -> Option<u32> {
        self.desired_refresh_hz_with(&crate::config::current())
    }

    fn desired_refresh_hz_with(&self, config: &crate::config::Config) -> Option<u32> {
        if !self.ac_display_locked {
            return self.profile_refresh_hz_with(config);
        }

        let hz = config.refresh_rate.balanced;

        (config.refresh_rate.enabled && !config.display_modes.enabled && hz > 0).then_some(hz)
    }

    /// The charger was unplugged (or auto-switching was turned off): profile
    /// switches control the refresh rate again. Returns whether the lock was
    /// held.
    fn release_ac_display_lock(&mut self) -> bool {
        let was_locked = std::mem::take(&mut self.ac_display_locked);
        if was_locked {
            log::info!("AC display lock cleared — charger unplugged");
        }
        was_locked
    }

    /// Updates lock/override state for a power-source event and returns what
    /// profile and refresh-rate actions the caller should take.
    fn plan_power_source_change(
        &mut self,
        source: crate::power_supply::PowerSource,
        is_initial: bool,
        config: &crate::config::Config,
    ) -> PowerSourcePlan {
        // Unplugging always ends the AC display lock, even if auto-switching
        // was disabled after the lock was taken.
        let unlocked = source == crate::power_supply::PowerSource::Battery
            && self.release_ac_display_lock();

        if !config.auto_switch {
            log::debug!("Auto-switching disabled, ignoring power source change to {:?}", source);
            return PowerSourcePlan {
                switch_to:         None,
                reconcile_refresh: unlocked && !config.display_modes.enabled,
                lock_ac_display:   false,
            };
        }

        // A manual profile change before the initial power-supply reading
        // arrived keeps that choice; on any real AC/Battery transition, a
        // prior manual override ends at this power state change.
        if self.auto_switch_manual_override {
            self.auto_switch_manual_override = false;
            if is_initial {
                log::info!("manual override active — skipping initial auto-switch");
                return PowerSourcePlan {
                    switch_to:         None,
                    reconcile_refresh: unlocked && !config.display_modes.enabled,
                    lock_ac_display:   false,
                };
            }
            log::info!(
                "Manual override active, clearing it due to AC power change to {:?}",
                source
            );
        }

        let target_profile = match source {
            crate::power_supply::PowerSource::AC => {
                log::info!("AC adapter connected, auto-switching to Balanced profile");
                Profile::Balanced
            }
            crate::power_supply::PowerSource::Battery => {
                log::info!("On battery power, auto-switching to Battery profile");
                Profile::Battery
            }
        };

        // A profile that is already active is not applied again by
        // `apply_profile(..., false)`, so its refresh rate (held back while on
        // AC) has to be reconciled explicitly.
        let already_active = self.power_profile == Some(target_profile);

        PowerSourcePlan {
            switch_to:         Some(target_profile),
            reconcile_refresh: unlocked && already_active && !config.display_modes.enabled,
            lock_ac_display:   target_profile == Profile::Balanced && !config.display_modes.enabled,
        }
    }

    /// Apply the active profile's refresh rate when the rate on screen may not
    /// match the profile (it was skipped while the AC display lock was held)
    /// and `apply_profile` was a no-op because the profile was already active.
    async fn apply_profile_refresh(&mut self) {
        if let Some(hz) = self.profile_refresh_hz() {
            let name = self.power_profile.map_or("active", Profile::name);
            log::info!("Setting display refresh rate to {}Hz for {} profile", hz, name);
            self.set_refresh_rate(hz, 0).await;
        }
    }

    /// Sets the display refresh rate (off the async runtime). A failure that
    /// may be transient schedules a retry with exponential backoff.
    async fn set_refresh_rate(&mut self, hz: u32, attempts: u32) {
        let result = run_set_refresh_rate(hz).await;
        self.record_refresh_result(hz, attempts, result);
    }

    /// Records the outcome of a refresh-rate change, scheduling a retry with
    /// exponential backoff after a failure that may be transient.
    fn record_refresh_result(&mut self, hz: u32, attempts: u32, result: RefreshResult) {
        self.pending_refresh = match result {
            Ok(Ok(())) => None,
            Ok(Err(why))
                if crate::display::is_retryable(&why) && attempts < REFRESH_RETRY_ATTEMPTS =>
            {
                let delay = REFRESH_RETRY_BASE
                    .saturating_mul(1 << attempts.min(16))
                    .min(REFRESH_RETRY_MAX);
                log::warn!(
                    "Failed to set display refresh rate to {}Hz: {}; retrying in {:?}{}",
                    hz,
                    why,
                    delay,
                    if self.display_session.is_none() { " after a session starts" } else { "" }
                );
                Some(PendingRefresh { hz, attempts: attempts + 1, next_try: Instant::now() + delay })
            }
            Ok(Err(why)) => {
                log::warn!("Failed to set display refresh rate to {}Hz: {}; giving up", hz, why);
                None
            }
            Err(why) => {
                log::error!("Setting the display refresh rate panicked: {}", why);
                None
            }
        };
    }

    /// Called once per display-poll tick: schedules the profile's refresh
    /// rate when a graphical session (re)starts, and returns the refresh
    /// change that is due now, if any. Never blocks on the session.
    fn due_refresh(&mut self) -> Option<PendingRefresh> {
        let session = crate::display::session_fingerprint();

        if session != self.display_session {
            self.display_session = session;

            // Compositors start at their own default mode (often the panel's
            // maximum rate), so a new session needs the profile's rate again.
            if session.is_some() && self.initial_set {
                if let Some(hz) = self.desired_refresh_hz() {
                    log::info!("Graphical session started; applying {}Hz refresh rate", hz);
                    // Give the compositor a moment to bring up its outputs.
                    self.pending_refresh = Some(PendingRefresh {
                        hz,
                        attempts: 0,
                        next_try: Instant::now() + REFRESH_RETRY_BASE,
                    });
                }
            }
        }

        // Without a session every attempt would fail; wait for one.
        self.display_session?;

        let pending = self.pending_refresh?;

        // The profile, the configuration or the AC display lock may have
        // changed since this was scheduled; a stale rate must not be applied.
        if self.desired_refresh_hz() != Some(pending.hz) {
            log::debug!("dropping stale {}Hz refresh-rate retry", pending.hz);
            self.pending_refresh = None;
            return None;
        }

        (Instant::now() >= pending.next_try).then_some(pending)
    }

    /// Applies `profile` unless it is already active (or `force` is set).
    ///
    /// The active profile is updated even when some parameters fail to apply;
    /// those failures are returned as one error message.
    async fn apply_profile(
        &mut self,
        context: &zbus::SignalContext<'_>,
        profile: Profile,
        force: bool,
    ) -> Result<(), String> {
        if !force && self.power_profile == Some(profile) {
            log::info!("profile was already set");
            return Ok(());
        }

        let name = profile.name();
        let _res = System76Power::power_profile_switch(context, name).await;

        let config = crate::config::current();
        // Backlight/keyboard dimming is opt-in and only applies to the Battery
        // profile.  Other profiles never touch the user's brightness.
        let set_brightness = config.profile.dim_on_battery && profile == Profile::Battery;

        // Applying a profile is many blocking sysfs writes plus helper
        // processes (ryzenadj, iw, …); keep it off the single-threaded runtime
        // so D-Bus requests are still served meanwhile. The daemon lock stays
        // held, so profile switches remain serialized.
        let refresh = config.refresh_rate.clone();
        let errors = tokio::task::spawn_blocking(move || {
            profiles::apply(profile, &config, set_brightness)
        })
        .await
        .map_err(|why| format!("applying the {} profile panicked: {}", name, why))?;

        self.power_profile = Some(profile);

        // Apply refresh rate if enabled. When not locked to AC, a newer profile
        // supersedes any retry still pending from the previous one.
        if !self.ac_display_locked {
            self.pending_refresh = None;
        }
        if refresh.enabled {
            let hz = match profile {
                Profile::Battery => refresh.battery,
                Profile::Balanced => refresh.balanced,
                Profile::Performance => refresh.performance,
            };

            if hz > 0 {
                if self.ac_display_locked {
                    log::info!(
                        "AC display lock active — skipping refresh rate change to {}Hz for {} profile",
                        hz, name
                    );
                } else {
                    log::info!("Setting display refresh rate to {}Hz for {} profile", hz, name);
                    self.set_refresh_rate(hz, 0).await;
                }
            }
        }

        if errors.is_empty() {
            return Ok(());
        }

        let mut message = String::from("Errors found when setting profile:");
        for error in errors {
            message.push_str("\n    - ");
            message.push_str(&error.to_string());
        }

        Err(message)
    }
}

#[derive(Clone)]
struct System76Power {
    daemon: Arc<Mutex<PowerDaemon>>,
    graphics: Arc<std::sync::Mutex<Graphics>>,
    /// Set while a runtime switch is changing hardware state; graphics queries
    /// are refused meanwhile.
    switch_in_progress: Arc<AtomicBool>,
    /// Set for the whole of any graphics mode change, including config
    /// persistence and the initramfs rebuild; only one mode change may run.
    mode_change_busy: Arc<AtomicBool>,
}

impl System76Power {
    /// A user-requested profile switch: arms the auto-switch override and
    /// applies the profile under one lock, then announces the new profile.
    async fn switch_profile(
        &self,
        context: &zbus::SignalContext<'_>,
        profile: Profile,
    ) -> zbus::fdo::Result<()> {
        let result = {
            let mut daemon = self.daemon.lock().await;
            daemon.note_manual_switch(profile);
            daemon.apply_profile(context, profile, false).await
        };

        // The profile is active even if some parameters failed to apply, so
        // clients are always told about it.
        self.emit_active_profile_changed().await;
        result.map_err(zbus_error_from_display)
    }

    /// Powers the dGPU on or off as the current graphics mode requires.
    fn apply_auto_graphics_power(&self) -> zbus::fdo::Result<()> {
        // Powering the GPU on or off must not overlap a mode change.
        let _busy = FlagGuard::acquire(&self.mode_change_busy).ok_or_else(mode_change_busy_error)?;
        let g = self.lock_graphics()?;
        g.auto_power().map_err(zbus_error_from_display)
    }

    fn lock_graphics(&self) -> zbus::fdo::Result<std::sync::MutexGuard<'_, Graphics>> {
        if self.switch_in_progress.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("Graphics switch in progress".into()));
        }
        match self.graphics.try_lock() {
            Ok(guard) => Ok(guard),
            Err(std::sync::TryLockError::WouldBlock) => {
                Err(zbus::fdo::Error::Failed("Graphics switch in progress".into()))
            }
            Err(std::sync::TryLockError::Poisoned(p)) => {
                log::warn!("Graphics mutex was poisoned; recovering");
                Ok(p.into_inner())
            }
        }
    }

    pub async fn emit_active_profile_changed(&self) {
        let (upp_connection, hadess_connection, profile) = {
            let this = self.daemon.lock().await;
            let Some((_, upp, hadess)) = this.connections.clone() else { return };

            let profile = this.power_profile.map_or("unknown", Profile::upp_name);
            (upp, hadess, profile)
        };

        let value = zvariant::Value::Str(zvariant::Str::from(profile));
        let changed = HashMap::from_iter(std::iter::once(("ActiveProfile", &value)));
        let invalidated = &[];

        if let Ok(context) = zbus::SignalContext::new(&upp_connection, POWER_PROFILES_DBUS_PATH) {
            let _res = zbus::fdo::Properties::properties_changed(
                &context,
                UPowerPowerProfiles::name(),
                &changed,
                invalidated,
            )
            .await;
        }

        if let Ok(context) =
            zbus::SignalContext::new(&hadess_connection, NET_HADESS_POWER_PROFILES_DBUS_PATH)
        {
            let _res = zbus::fdo::Properties::properties_changed(
                &context,
                NetHadessPowerProfiles::name(),
                &changed,
                invalidated,
            )
            .await;
        }
    }
}

// Every handler takes `&self`: zbus then runs them under a shared lock, so a
// call waiting on the user (a polkit prompt) does not hold up the others.
#[zbus::dbus_interface(name = "com.system76.PowerDaemon")]
impl System76Power {
    async fn battery(
        &self,
        #[zbus(signal_context)] context: zbus::SignalContext<'_>,
    ) -> zbus::fdo::Result<()> {
        self.switch_profile(&context, Profile::Battery).await
    }

    async fn balanced(
        &self,
        #[zbus(signal_context)] context: zbus::SignalContext<'_>,
    ) -> zbus::fdo::Result<()> {
        self.switch_profile(&context, Profile::Balanced).await
    }

    async fn performance(
        &self,
        #[zbus(signal_context)] context: zbus::SignalContext<'_>,
    ) -> zbus::fdo::Result<()> {
        self.switch_profile(&context, Profile::Performance).await
    }

    #[dbus_interface(out_args("profile"))]
    async fn get_profile(&self) -> zbus::fdo::Result<String> {
        Ok(self.daemon.lock().await.power_profile.map_or("", Profile::name).to_owned())
    }

    #[dbus_interface(out_args("required"))]
    async fn get_external_displays_require_dgpu(&self) -> zbus::fdo::Result<bool> {
        let g = self.lock_graphics()?;
        g.get_external_displays_require_dgpu().map_err(zbus_error_from_display)
    }

    #[dbus_interface(out_args("vendor"))]
    async fn get_default_graphics(&self) -> zbus::fdo::Result<String> {
        let g = self.lock_graphics()?;
        g.get_default_graphics()
            .map_err(zbus_error_from_display)
            .map(|mode| <&'static str>::from(mode).to_owned())
    }

    #[dbus_interface(out_args("vendor"))]
    async fn get_graphics(&self) -> zbus::fdo::Result<String> {
        let g = self.lock_graphics()?;
        g.get_vendor()
            .map_err(zbus_error_from_display)
            .map(|mode| <&'static str>::from(mode).to_owned())
    }

    async fn set_graphics(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::MessageHeader<'_>,
        vendor: &str,
    ) -> zbus::fdo::Result<()> {
        let mode = parse_graphics_mode(vendor)?;
        authorize(connection, &header, GRAPHICS_POLICY).await?;

        // Held until the config is written and the initramfs rebuilt, so this
        // cannot overlap a runtime switch (or its background rebuild).
        let busy = FlagGuard::acquire(&self.mode_change_busy).ok_or_else(mode_change_busy_error)?;

        let graphics = self.graphics.clone();
        tokio::task::spawn_blocking(move || {
            let _busy = busy;
            lock_recovering(&graphics).set_vendor(mode)
        })
        .await
        .map_err(zbus_error_from_display)?
        .map_err(zbus_error_from_display)
    }

    /// Switch the graphics mode at runtime without a reboot.
    ///
    /// Validates request compatibility fast, then spawns background orchestration.
    /// Emits `GraphicsModeChanged` on success or `GraphicsSwitchFailed` on error.
    /// After a real (not no-op) switch, `GraphicsInitramfsDone` follows once the
    /// background initramfs rebuild finishes; until then the recorded status
    /// keeps `in_progress: true` and further mode changes are refused.
    ///
    /// Note: models where external displays are wired exclusively through the
    /// dGPU (e.g. oryp*, addw*, serw*) will return an error — use `SetGraphics`
    /// on those systems and reboot instead.
    async fn set_graphics_runtime(
        &self,
        #[zbus(signal_context)] ctx: zbus::SignalContext<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::MessageHeader<'_>,
        vendor: &str,
    ) -> zbus::fdo::Result<()> {
        let mode = parse_graphics_mode(vendor)?;
        authorize(connection, &header, GRAPHICS_POLICY).await?;
        let target = <&'static str>::from(mode).to_owned();

        // `busy` covers the whole operation, including the initramfs rebuild and
        // the final status write. `switching` covers only the hardware switch,
        // during which other graphics queries are refused.
        let busy = FlagGuard::acquire(&self.mode_change_busy).ok_or_else(mode_change_busy_error)?;
        let switching =
            FlagGuard::acquire(&self.switch_in_progress).ok_or_else(mode_change_busy_error)?;

        let from_mode = {
            let g = lock_recovering(&self.graphics);
            if !g.can_switch() {
                return Err(zbus::fdo::Error::Failed(
                    "Graphics switching is not supported on this device".into(),
                ));
            }
            let from = g.get_vendor().map_err(zbus_error_from_display)?;
            let live = crate::graphics::transition::LiveState::probe(&g)
                .map_err(zbus_error_from_display)?;
            let ext_req =
                g.get_external_displays_require_dgpu().map_err(zbus_error_from_display)?;
            let policy = crate::config::current().graphics.runtime_restart_dm;
            match crate::graphics::transition::plan_transition(from, mode, &live, policy, ext_req) {
                crate::graphics::transition::PlanOutcome::NoChange => {
                    log::info!("Already in {:?} graphics mode with matching state", mode);
                    // No initramfs rebuild follows, so `in_progress` is false and
                    // no `GraphicsInitramfsDone` will be emitted.
                    record_switch_status(&GraphicsSwitchStatus {
                        timestamp: now_secs(),
                        from: <&'static str>::from(from).to_owned(),
                        to: target.clone(),
                        in_progress: false,
                        success: true,
                        stage: Some(SwitchStage::Done),
                        error: None,
                        rolled_back: false,
                        dm_restarted: None,
                        dm_restart_error: None,
                        initramfs_success: None,
                    });
                    let ctx_c1 = ctx.to_owned();
                    tokio::spawn(async move {
                        let _ = System76Power::graphics_mode_changed(&ctx_c1, &target).await;
                    });
                    return Ok(());
                }
                crate::graphics::transition::PlanOutcome::Rejected(err) => {
                    return Err(zbus_error_from_display(err));
                }
                crate::graphics::transition::PlanOutcome::Plan(_) => (),
            }

            from
        };

        record_switch_status(&GraphicsSwitchStatus {
            timestamp: now_secs(),
            from: <&'static str>::from(from_mode).to_owned(),
            to: target.clone(),
            in_progress: true,
            success: false,
            stage: Some(SwitchStage::Initial),
            error: None,
            rolled_back: false,
            dm_restarted: None,
            dm_restart_error: None,
            initramfs_success: None,
        });

        let graphics = self.graphics.clone();
        let from_str = <&'static str>::from(from_mode).to_owned();
        let ctx_owned = ctx.to_owned();

        tokio::task::spawn_blocking(move || {
            // Released only when this closure returns, after the final status
            // write, so a later request cannot interleave with persistence.
            let _busy = busy;

            let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                lock_recovering(&graphics).switch_runtime(mode)
            }));

            drop(switching);

            match panic_res {
                Ok(Ok(report)) => {
                    log::info!("Runtime graphics switch to {} succeeded", target);
                    if let Some(ref why) = report.dm_restart_error {
                        log::error!("Display manager did not restart after switch: {}", why);
                    }
                    record_switch_status(&GraphicsSwitchStatus {
                        timestamp: now_secs(),
                        from: from_str.clone(),
                        to: target.clone(),
                        // Still in progress: the initramfs rebuild follows.
                        in_progress: true,
                        success: true,
                        stage: Some(report.stage_reached),
                        error: None,
                        rolled_back: false,
                        dm_restarted: report.dm_restarted.clone(),
                        dm_restart_error: report.dm_restart_error.clone(),
                        initramfs_success: None,
                    });

                    let v_clone = target.clone();
                    let ctx_c1 = ctx_owned.clone();
                    tokio::runtime::Handle::current().block_on(async move {
                        System76Power::graphics_mode_changed(&ctx_c1, &v_clone)
                            .await
                            .unwrap_or_else(|e| log::warn!("Failed to emit GraphicsModeChanged: {}", e));
                    });

                    log::info!("Background initramfs rebuild starting");
                    let (cmd, arg) = update_initramfs_cmd();
                    let initramfs_success = std::process::Command::new(cmd)
                        .arg(arg)
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    log::info!(
                        "Background initramfs rebuild {}",
                        if initramfs_success { "succeeded" } else { "failed" }
                    );

                    record_switch_status(&GraphicsSwitchStatus {
                        timestamp: now_secs(),
                        from: from_str,
                        to: target.clone(),
                        in_progress: false,
                        success: true,
                        stage: Some(report.stage_reached),
                        error: None,
                        rolled_back: false,
                        dm_restarted: report.dm_restarted,
                        dm_restart_error: report.dm_restart_error,
                        initramfs_success: Some(initramfs_success),
                    });

                    let ctx_c2 = ctx_owned;
                    tokio::runtime::Handle::current().block_on(async move {
                        System76Power::graphics_initramfs_done(&ctx_c2, &target, initramfs_success)
                            .await
                            .unwrap_or_else(|e| log::warn!("Failed to emit GraphicsInitramfsDone: {}", e));
                    });
                }
                Ok(Err(err)) => {
                    log::error!("Runtime graphics switch to {} failed: {}", target, err);
                    let (stage, stage_name, rolled_back, dm_restart_error) = match &err {
                        crate::graphics::GraphicsDeviceError::RuntimeSwitch {
                            stage,
                            rolled_back,
                            dm_restart_error,
                            ..
                        } => (
                            Some(*stage),
                            format!("{:?}", stage),
                            *rolled_back,
                            dm_restart_error.clone(),
                        ),
                        _ => (None, String::from("Unknown"), false, None),
                    };

                    record_switch_status(&GraphicsSwitchStatus {
                        timestamp: now_secs(),
                        from: from_str,
                        to: target.clone(),
                        in_progress: false,
                        success: false,
                        stage,
                        error: Some(err.to_string()),
                        rolled_back,
                        dm_restarted: None,
                        dm_restart_error,
                        initramfs_success: None,
                    });

                    let err_str = err.to_string();
                    let ctx_c = ctx_owned;
                    tokio::runtime::Handle::current().block_on(async move {
                        System76Power::graphics_switch_failed(
                            &ctx_c,
                            &target,
                            &stage_name,
                            &err_str,
                            rolled_back,
                        )
                        .await
                        .unwrap_or_else(|e| log::warn!("Failed to emit GraphicsSwitchFailed: {}", e));
                    });
                }
                Err(panic_err) => {
                    log::error!("Runtime graphics switch panicked: {:?}", panic_err);
                    record_switch_status(&GraphicsSwitchStatus {
                        timestamp: now_secs(),
                        from: from_str,
                        to: target.clone(),
                        in_progress: false,
                        success: false,
                        stage: None,
                        error: Some("internal panic during switch".into()),
                        rolled_back: false, // DmGuard might have worked, but we can't tell easily
                        dm_restarted: None,
                        dm_restart_error: None,
                        initramfs_success: None,
                    });

                    let ctx_c = ctx_owned;
                    tokio::runtime::Handle::current().block_on(async move {
                        System76Power::graphics_switch_failed(
                            &ctx_c,
                            &target,
                            "Panic",
                            "internal panic during switch",
                            false,
                        )
                        .await
                        .unwrap_or_else(|e| log::warn!("Failed to emit GraphicsSwitchFailed: {}", e));
                    });
                }
            }
        });

        Ok(())
    }

    #[dbus_interface(out_args("status"))]
    async fn get_graphics_switch_status(&self) -> zbus::fdo::Result<String> {
        let path = std::path::Path::new(GRAPHICS_SWITCH_STATUS_PATH);
        if path.exists() {
            std::fs::read_to_string(path).map_err(zbus_error_from_display)
        } else {
            Ok(String::from("{}"))
        }
    }

    #[dbus_interface(out_args("desktop"))]
    async fn get_desktop(&self) -> zbus::fdo::Result<bool> {
        let g = self.lock_graphics()?;
        Ok(g.is_desktop())
    }

    #[dbus_interface(out_args("switchable"))]
    async fn get_switchable(&self) -> zbus::fdo::Result<bool> {
        let g = self.lock_graphics()?;
        Ok(g.can_switch())
    }

    #[dbus_interface(out_args("power"))]
    async fn get_graphics_power(&self) -> zbus::fdo::Result<bool> {
        let g = self.lock_graphics()?;
        g.get_power().map_err(zbus_error_from_display)
    }

    async fn set_graphics_power(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::MessageHeader<'_>,
        power: bool,
    ) -> zbus::fdo::Result<()> {
        authorize(connection, &header, GRAPHICS_POLICY).await?;
        // Powering the GPU on or off must not overlap a mode change.
        let _busy = FlagGuard::acquire(&self.mode_change_busy).ok_or_else(mode_change_busy_error)?;
        let g = self.lock_graphics()?;
        g.set_power(power).map_err(zbus_error_from_display)
    }

    async fn auto_graphics_power(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::MessageHeader<'_>,
    ) -> zbus::fdo::Result<()> {
        authorize(connection, &header, GRAPHICS_POLICY).await?;
        self.apply_auto_graphics_power()
    }

    #[dbus_interface(out_args("start", "end"))]
    async fn get_charge_thresholds(&self) -> zbus::fdo::Result<(u8, u8)> {
        get_charge_thresholds().map_err(zbus_error_from_display)
    }

    async fn set_charge_thresholds(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::MessageHeader<'_>,
        thresholds: (u8, u8),
    ) -> zbus::fdo::Result<()> {
        authorize(connection, &header, THRESHOLD_POLICY).await?;
        set_charge_thresholds(thresholds).map_err(zbus_error_from_display)
    }

    #[dbus_interface(out_args("profiles"))]
    async fn get_charge_profiles(&self) -> zbus::fdo::Result<Vec<ChargeProfile>> {
        Ok(get_charge_profiles())
    }

    #[dbus_interface(signal)]
    async fn hot_plug_detect(context: &zbus::SignalContext<'_>, port: u64) -> zbus::Result<()>;

    #[dbus_interface(signal)]
    async fn power_profile_switch(
        context: &zbus::SignalContext<'_>,
        profile: &str,
    ) -> zbus::Result<()>;

    /// Emitted immediately after a runtime graphics mode switch completes.
    /// The `mode` argument is the new graphics mode string (e.g. `"hybrid"`).
    #[dbus_interface(signal)]
    async fn graphics_mode_changed(
        context: &zbus::SignalContext<'_>,
        mode: &str,
    ) -> zbus::Result<()>;

    /// Emitted when a runtime graphics mode switch fails.
    #[dbus_interface(signal)]
    async fn graphics_switch_failed(
        context: &zbus::SignalContext<'_>,
        target: &str,
        stage: &str,
        error: &str,
        rolled_back: bool,
    ) -> zbus::Result<()>;

    /// Emitted when the background initramfs rebuild triggered by
    /// `SetGraphicsRuntime` finishes. `success` is `true` if the rebuild
    /// command exited with status 0.
    #[dbus_interface(signal)]
    async fn graphics_initramfs_done(
        context: &zbus::SignalContext<'_>,
        mode: &str,
        success: bool,
    ) -> zbus::Result<()>;
}

struct UPowerPowerProfiles(Arc<Mutex<PowerDaemon>>);

/// Limits on profile holds, which any local user may request.
const MAX_HOLDS: usize = 256;
const MAX_HOLDS_PER_CALLER: usize = 16;
const MAX_HOLD_TEXT: usize = 256;

/// The unique bus name of the caller of the message with `header`.
fn sender_of(header: &zbus::MessageHeader<'_>) -> zbus::fdo::Result<String> {
    header
        .sender()
        .ok()
        .flatten()
        .map(ToString::to_string)
        .ok_or_else(|| zbus::fdo::Error::AccessDenied("request has no sender".into()))
}

/// Drops the profile holds of callers that leave the bus without releasing
/// them, so a hold never outlives the program that asked for it.
async fn release_holds_of_vanished_callers(
    connection: zbus::Connection,
    daemon: Arc<Mutex<PowerDaemon>>,
) -> zbus::Result<()> {
    use futures_lite::StreamExt;

    let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
    // Only names that lost their owner (empty new owner).
    let mut vanished = dbus.receive_name_owner_changed_with_args(&[(2, "")]).await?;

    while let Some(signal) = vanished.next().await {
        let Ok(args) = signal.args() else { continue };
        let name = args.name().as_str();

        let released = {
            let mut daemon = daemon.lock().await;
            let before = daemon.held_profiles.len();
            daemon.held_profiles.retain(|(.., owner)| owner != name);
            before - daemon.held_profiles.len()
        };

        if released > 0 {
            log::info!("{} left the bus; released its {} profile hold(s)", name, released);
            UPowerPowerProfiles(daemon.clone()).apply_held_profile().await;
        }
    }

    Ok(())
}

impl UPowerPowerProfiles {
    pub async fn apply_held_profile(&mut self) {
        let mut set_profile = "balanced";

        for (_, profile, ..) in &self.0.lock().await.held_profiles {
            match *profile {
                "power-saver" => {
                    set_profile = "power-saver";
                    break;
                }
                "performance" => set_profile = "performance",
                _ => (),
            }
        }

        self.set_active_profile(set_profile).await;
    }
}

#[zbus::dbus_interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl UPowerPowerProfiles {
    #[dbus_interface(out_args("cookie"))]
    async fn hold_profile(
        &mut self,
        #[zbus(header)] header: zbus::MessageHeader<'_>,
        profile: &str,
        reason: &str,
        application_id: &str,
    ) -> zbus::fdo::Result<u32> {
        let owner = sender_of(&header)?;

        if reason.len() > MAX_HOLD_TEXT || application_id.len() > MAX_HOLD_TEXT {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "reason and application id are limited to {} bytes",
                MAX_HOLD_TEXT
            )));
        }

        let mut this = self.0.lock().await;

        let own = this.held_profiles.iter().filter(|(.., o)| *o == owner).count();
        if own >= MAX_HOLDS_PER_CALLER || this.held_profiles.len() >= MAX_HOLDS {
            return Err(zbus::fdo::Error::LimitsExceeded("too many profile holds".into()));
        }

        let id = this.profile_ids;

        let profile_static = match profile {
            "power-saver" => "power-saver",
            "balanced" => "balanced",
            "performance" => "performance",
            _ => return Err(zbus::fdo::Error::Failed(String::from("unknown power profile"))),
        };

        this.profile_ids = this.profile_ids.wrapping_add(1);
        this.held_profiles.push((id, profile_static, reason.into(), application_id.into(), owner));
        drop(this);

        self.apply_held_profile().await;

        Ok(id)
    }

    async fn release_profile(
        &mut self,
        #[zbus(header)] header: zbus::MessageHeader<'_>,
        cookie: u32,
    ) {
        // A hold can only be released by the caller that took it.
        let Ok(owner) = sender_of(&header) else { return };
        let mut this = self.0.lock().await;

        if let Some(pos) = this
            .held_profiles
            .iter()
            .position(|(id, .., held_by)| *id == cookie && *held_by == owner)
        {
            this.held_profiles.swap_remove(pos);
            drop(this);

            self.apply_held_profile().await;

            let this = self.0.lock().await;
            let Some((_, ref connection, _)) = this.connections else {
                return;
            };

            if let Ok(context) = zbus::SignalContext::new(connection, POWER_PROFILES_DBUS_PATH) {
                let _res = Self::profile_released(&context, cookie);
            }
        }
    }

    #[dbus_interface(signal)]
    async fn profile_released(context: &zbus::SignalContext<'_>, cookie: u32) -> zbus::Result<()>;

    #[dbus_interface(property)]
    async fn active_profile(&self) -> &str {
        self.0.lock().await.power_profile.map_or("unknown", Profile::upp_name)
    }

    #[dbus_interface(property)]
    async fn set_active_profile(&mut self, profile: &str) {
        let Some(profile) = Profile::from_upp_name(profile) else {
            return;
        };

        let mut this = self.0.lock().await;

        // A manual profile change arms the override so the next automatic
        // switch is suppressed (only after startup finished).
        this.note_manual_switch(profile);

        let Some((ref connection, ..)) = this.connections else {
            return;
        };

        if let Ok(context) = zbus::SignalContext::new(connection, DBUS_PATH) {
            if let Err(why) = this.apply_profile(&context, profile, false).await {
                log::warn!("{}", why);
            }
        }
    }

    #[dbus_interface(property)]
    async fn profiles(&self) -> Vec<HashMap<&'static str, zvariant::Value>> {
        vec![
            {
                let mut map = HashMap::new();
                map.insert("Profile", zvariant::Value::Str(zvariant::Str::from("balanced")));
                map
            },
            {
                let mut map = HashMap::new();
                map.insert("Profile", zvariant::Value::Str(zvariant::Str::from("performance")));
                map
            },
            {
                let mut map = HashMap::new();
                map.insert("Profile", zvariant::Value::Str(zvariant::Str::from("power-saver")));
                map
            },
        ]
    }

    #[dbus_interface(property)]
    async fn performance_degraded(&self) -> &str { "" }

    #[dbus_interface(property)]
    async fn performance_inhibited(&self) -> &str { "" }

    #[dbus_interface(property)]
    async fn active_profile_holds(&self) -> Vec<HashMap<String, zvariant::Value>> { Vec::new() }

    #[dbus_interface(property)]
    async fn actions(&self) -> Vec<String> { vec![] }

    #[dbus_interface(property)]
    async fn version(&self) -> &str { concat!("system76-power ", env!("CARGO_PKG_VERSION")) }
}

pub struct NetHadessPowerProfiles(UPowerPowerProfiles);

#[zbus::dbus_interface(name = "net.hadess.PowerProfiles")]
impl NetHadessPowerProfiles {
    #[dbus_interface(property)]
    async fn active_profile(&self) -> &str { self.0.active_profile().await }

    #[dbus_interface(property)]
    async fn set_active_profile(&mut self, profile: &str) {
        self.0.set_active_profile(profile).await
    }

    #[dbus_interface(property)]
    async fn performance_inhibited(&self) -> &str { self.0.performance_inhibited().await }

    #[dbus_interface(property)]
    async fn profiles(&self) -> Vec<HashMap<&'static str, zvariant::Value>> {
        self.0.profiles().await
    }

    #[dbus_interface(property)]
    async fn actions(&self) -> Vec<String> { self.0.actions().await }
}

#[tokio::main(flavor = "current_thread")]
#[allow(clippy::too_many_lines)]
pub async fn daemon() -> anyhow::Result<()> {
    // Install the signal handlers immediately: `signal()` sets the handler
    // synchronously, so SIGHUP is caught even during the window before the
    // D-Bus name is acquired (systemd's Type=dbus readiness signal).
    let int = signal(SignalKind::interrupt()).unwrap();
    let hup = signal(SignalKind::hangup()).unwrap();
    let term = signal(SignalKind::terminate()).unwrap();
    let signal_handling_fut = signal_handling(int, hup, term);

    let _ = crate::config::reload();
    let graphics = Arc::new(std::sync::Mutex::new(Graphics::new()?));
    let switch_in_progress = Arc::new(AtomicBool::new(false));
    let daemon = PowerDaemon::new(crate::display::session_fingerprint());

    let nvidia_exists = !graphics.lock().unwrap().nvidia.is_empty();

    NmiWatchdog.set(b"0");

    // Get the NVIDIA device ID before potentially removing it.
    let nvidia_device_id = if nvidia_exists {
        fs::read_to_string("/sys/bus/pci/devices/0000:01:00.0/device").ok()
    } else {
        None
    };

    let daemon = Arc::new(Mutex::new(daemon));
    let system76_daemon = System76Power {
        daemon: daemon.clone(),
        graphics,
        switch_in_progress,
        mode_change_busy: Arc::new(AtomicBool::new(false)),
    };

    match system76_daemon.apply_auto_graphics_power() {
        Ok(()) => (),
        Err(err) => {
            log::warn!("Failed to set automatic graphics power: {}", err);
        }
    }

    let vendor = fs::read_to_string("/sys/class/dmi/id/sys_vendor")?;
    let model = fs::read_to_string("/sys/class/dmi/id/product_version")?;
    match runtime_pm_quirks(&vendor, &model) {
        Ok(()) => (),
        Err(err) => {
            log::warn!("Failed to set runtime power management quirks: {}", err);
        }
    }

    // Register DBus interface for org.freedesktop.UPower.PowerProfiles.
    // This is used by powerprofilesctl
    let upp_connection = zbus::ConnectionBuilder::system()
        .context("failed to create zbus connection builder")?
        .name(POWER_PROFILES_DBUS_NAME)
        .context("unable to register name")?
        .serve_at(POWER_PROFILES_DBUS_PATH, UPowerPowerProfiles(daemon.clone()))
        .context("unable to serve")?
        .build()
        .await
        .context("unable to create system service for org.freedesktop.UPower.PowerProfiles")?;

    // Register DBus interface for net.hadess.PowerProfiles.
    // This is used by gnome-shell
    let hadess_connection = zbus::ConnectionBuilder::system()
        .context("failed to create zbus connection builder")?
        .name(NET_HADESS_POWER_PROFILES_DBUS_NAME)
        .context("unable to register name")?
        .serve_at(
            NET_HADESS_POWER_PROFILES_DBUS_PATH,
            NetHadessPowerProfiles(UPowerPowerProfiles(daemon)),
        )
        .context("unable to serve")?
        .build()
        .await
        .context("unable to create system service for net.hadess.PowerProfiles")?;

    // Register DBus interface for com.system76.PowerDaemon.
    let connection = zbus::ConnectionBuilder::system()
        .context("failed to create zbus connection builder")?
        .name(DBUS_NAME)
        .context("unable to register name")?
        .serve_at(DBUS_PATH, system76_daemon.clone())
        .context("unable to serve")?
        .build()
        .await
        .context("unable to create system service for com.system76.PowerDaemon")?;

    {
        let connection = upp_connection.clone();
        let daemon = system76_daemon.daemon.clone();
        tokio::spawn(async move {
            if let Err(why) = release_holds_of_vanished_callers(connection, daemon).await {
                log::error!("no longer watching for callers leaving the bus: {}", why);
            }
        });
    }

    system76_daemon.daemon.lock().await.connections =
        Some((connection.clone(), upp_connection, hadess_connection));

    let context = zbus::SignalContext::new(&connection, DBUS_PATH)
        .context("unable to create signal context")?;

    if let Err(why) = system76_daemon.balanced(context.clone()).await {
        log::warn!("Failed to set initial profile: {}", why);
    }

    system76_daemon.daemon.lock().await.initial_set = true;

    // Create channel for AC power monitoring
    let (power_tx, mut power_rx) = tokio::sync::mpsc::unbounded_channel();
    
    // Spawn async AC power monitoring task, driven by kernel uevents on a Netlink socket.
    // Retries with exponential backoff on socket errors so auto-switching survives transient
    // kernel-level failures without requiring a daemon restart. `last_sent` outlives each
    // attempt, so a restart does not repeat a power source the handler already acted on.
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(1);
        let mut last_sent = None;
        loop {
            match crate::power_supply::monitor_channel(&power_tx, &mut last_sent).await {
                Ok(()) => {
                    // Channel closed cleanly (receiver dropped) — no point retrying.
                    log::info!("AC power monitoring stopped (channel closed)");
                    break;
                }
                Err(e) => {
                    log::warn!(
                        "AC power monitoring failed: {}. Retrying in {:?}...",
                        e,
                        delay
                    );
                    sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(60));
                }
            }
        }
    });

    // Handle power source changes in the async runtime
    let daemon_clone = system76_daemon.daemon.clone();
    let system76_clone = system76_daemon.clone();
    let context_clone = context.clone();
    
    tokio::spawn(async move {
        log::info!("Power source change handler started, waiting for events...");
        let mut initial_event = true;
        while let Some(source) = power_rx.recv().await {
            let is_initial = std::mem::replace(&mut initial_event, false);
            log::info!("Received power source event: {:?}", source);
            let mut daemon = daemon_clone.lock().await;
            let config = crate::config::current();

            // Unplugging always ends the AC display lock, even when
            // auto-switching was disabled after the lock was acquired.
            let plan = daemon.plan_power_source_change(source, is_initial, &config);

            if !config.auto_switch {
                if plan.reconcile_refresh {
                    daemon.apply_profile_refresh().await;
                }
                continue;
            }

            log::info!("Auto-switching is enabled, processing power source change to {:?}", source);

            // (a) Display-mode switching is independent of profile switching.
            if config.display_modes.enabled {
                log::info!("Display mode switching is enabled for AC power changes");

                match source {
                    crate::power_supply::PowerSource::AC => {
                        log::info!("AC adapter connected, checking for AC display mode");
                        if let Some(mode_spec) = &config.display_modes.ac_mode.clone() {
                            if let Err(e) = run_set_display_mode(mode_spec.clone()).await {
                                log::error!("Failed to set AC display mode: {}", e);
                            } else {
                                daemon.ac_display_locked = true;
                                log::info!("AC display lock set — refresh rate will not change until charger is unplugged");
                            }
                        } else {
                            log::warn!("Display mode switching enabled but no AC mode configured");
                        }
                    }
                    crate::power_supply::PowerSource::Battery => {
                        if let Some(mode_spec) = &config.display_modes.battery_mode.clone() {
                            if let Err(e) = run_set_display_mode(mode_spec.clone()).await {
                                log::error!("Failed to set battery display mode: {}", e);
                            } else {
                                log::info!("Battery display mode successfully applied");
                            }
                        } else {
                            log::warn!("Display mode switching enabled but no battery mode configured");
                        }
                    }
                }
            } else {
                log::info!("Display mode switching disabled, using profile-based auto-switching");
            }

            // (b) Profile switching.
            let Some(target_profile) = plan.switch_to else {
                if plan.reconcile_refresh {
                    daemon.apply_profile_refresh().await;
                }
                drop(daemon);
                continue;
            };

            let result = daemon.apply_profile(&context_clone, target_profile, false).await;
            if plan.reconcile_refresh {
                daemon.apply_profile_refresh().await;
            }

            // Set the lock once the AC profile is active. Errors from single
            // parameters (e.g. ryzenadj) do not undo the switch itself.
            if plan.lock_ac_display {
                daemon.ac_display_locked = true;
                log::info!("AC display lock set — refresh rate will not change until charger is unplugged");
            }

            match result {
                Ok(()) => log::info!("Auto-switch to {} profile successful", target_profile.name()),
                Err(e) => {
                    log::error!("Auto-switch to {} profile had errors: {}", target_profile.name(), e);
                }
            }

            // The profile is active even if some parameters failed, so always
            // notify clients. Drop the lock before emitting signals.
            drop(daemon);
            system76_clone.emit_active_profile_changed().await;
        }
        
        log::warn!("Power monitoring channel closed, auto-switching stopped");
    });

    // Session display polling runs apart from the main loop (fan control).
    tokio::spawn(display_poll_loop(system76_daemon.daemon.clone()));

    // Spawn hid backlight daemon
    let _hid_backlight = thread::spawn(hid_backlight::daemon);
    let mut fan_daemon = FanDaemon::new(nvidia_exists);
    let mut hpd_res = unsafe { HotPlugDetect::new(nvidia_device_id) };
    let mux_res = unsafe { mux::DisplayPortMux::new() };
    let mut hpd = || -> [bool; 4] {
        if let Ok(ref mut hpd) = hpd_res {
            unsafe { hpd.detect() }
        } else {
            [false; 4]
        }
    };

    let main_loop = async move {
        let mut last = hpd();

        while CONTINUE.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(1000)).await;

            // A SIGHUP reloaded the configuration; re-apply the active profile
            // so the new settings take effect immediately.
            if RELOAD.swap(false, Ordering::SeqCst) {
                let mut daemon = system76_daemon.daemon.lock().await;
                if !crate::config::current().auto_switch {
                    daemon.release_ac_display_lock();
                }
                let profile = daemon.power_profile.unwrap_or(Profile::Balanced);

                match daemon.apply_profile(&context, profile, true).await {
                    Ok(()) => log::info!("re-applied {} profile after config reload", profile.name()),
                    Err(e) => log::warn!(
                        "failed to re-apply {} profile after config reload: {}",
                        profile.name(),
                        e
                    ),
                }

                drop(daemon);
                system76_daemon.emit_active_profile_changed().await;
            }

            fan_daemon.step();

            // HACK: As of Linux 6.9.3, TBT5 controller must be active for HPD
            // to work on USB-C ports.
            match thunderbolt_hotplug_wakeup(&vendor, &model) {
                Ok(()) => (),
                Err(err) => {
                    log::warn!("Failed to wakeup thunderbolt on hotplug: {}", err);
                }
            }

            let hpd = hpd();
            for i in 0..hpd.len() {
                if hpd[i] != last[i] && hpd[i] {
                    log::info!("HotPlugDetect {}", i);
                    let _res = System76Power::hot_plug_detect(&context, i as u64).await;
                }
            }

            last = hpd;

            if let Ok(ref mux) = mux_res {
                unsafe {
                    mux.step();
                }
            }
        }
    };

    log::info!("Handling dbus requests");
    futures_lite::future::zip(signal_handling_fut, main_loop).await;

    log::info!("daemon exited from loop");
    Ok(())
}

fn zbus_error_from_display<E: Display>(why: E) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(format!("{}", why))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, power_supply::PowerSource};

    fn test_config() -> Config {
        let mut cfg = Config::default();
        cfg.auto_switch = true;
        cfg.refresh_rate.enabled = true;
        cfg.refresh_rate.battery = 60;
        cfg.refresh_rate.balanced = 240;
        cfg.refresh_rate.performance = 240;
        cfg.display_modes.enabled = false;
        cfg
    }

    #[test]
    fn unplug_after_manual_switch_on_ac_clears_lock_and_switches_to_battery() {
        let cfg = test_config();
        let mut daemon = PowerDaemon::new(Some(1));
        daemon.initial_set = true;

        // Startup on AC -> Balanced, locks AC display.
        let plan = daemon.plan_power_source_change(PowerSource::AC, true, &cfg);
        assert_eq!(
            plan,
            PowerSourcePlan {
                switch_to:         Some(Profile::Balanced),
                reconcile_refresh: false,
                lock_ac_display:   true,
            }
        );
        daemon.power_profile = Some(Profile::Balanced);
        daemon.ac_display_locked = plan.lock_ac_display;

        // User manually switches to Battery and back to Balanced while on AC.
        daemon.power_profile = Some(Profile::Battery);
        daemon.auto_switch_manual_override = true;
        daemon.power_profile = Some(Profile::Balanced);

        // Unplugging must clear both the override and the AC display lock, and
        // switch to Battery (not skip the transition).
        let plan = daemon.plan_power_source_change(PowerSource::Battery, false, &cfg);
        assert!(!daemon.ac_display_locked);
        assert!(!daemon.auto_switch_manual_override);
        assert_eq!(
            plan,
            PowerSourcePlan {
                switch_to:         Some(Profile::Battery),
                reconcile_refresh: false,
                lock_ac_display:   false,
            }
        );
    }

    #[test]
    fn unplug_while_battery_already_active_reconciles_refresh_rate() {
        let cfg = test_config();
        let mut daemon = PowerDaemon::new(Some(1));
        daemon.initial_set = true;
        daemon.ac_display_locked = true;
        // User manually chose Battery while plugged in (screen stayed at 240Hz
        // under the AC display lock).
        daemon.power_profile = Some(Profile::Battery);
        daemon.auto_switch_manual_override = true;

        let plan = daemon.plan_power_source_change(PowerSource::Battery, false, &cfg);
        assert!(!daemon.ac_display_locked);
        assert_eq!(
            plan,
            PowerSourcePlan {
                switch_to:         Some(Profile::Battery),
                reconcile_refresh: true,
                lock_ac_display:   false,
            }
        );
        assert_eq!(daemon.profile_refresh_hz_with(&cfg), Some(60));
    }

    #[test]
    fn unplug_with_auto_switch_disabled_still_releases_ac_lock_and_reconciles() {
        let mut cfg = test_config();
        let mut daemon = PowerDaemon::new(Some(1));
        daemon.initial_set = true;
        daemon.power_profile = Some(Profile::Battery);
        daemon.ac_display_locked = true;

        // Config reload disabled auto_switch while the lock was held on AC.
        cfg.auto_switch = false;

        let plan = daemon.plan_power_source_change(PowerSource::Battery, false, &cfg);
        assert!(!daemon.ac_display_locked);
        assert_eq!(
            plan,
            PowerSourcePlan {
                switch_to:         None,
                reconcile_refresh: true,
                lock_ac_display:   false,
            }
        );
        assert_eq!(daemon.profile_refresh_hz_with(&cfg), Some(60));
    }

    #[test]
    fn manual_override_before_initial_reading_skips_only_initial_event() {
        let cfg = test_config();
        let mut daemon = PowerDaemon::new(Some(1));
        daemon.initial_set = true;
        daemon.power_profile = Some(Profile::Performance);
        daemon.auto_switch_manual_override = true;

        // Initial reading is skipped because a manual choice happened first.
        let plan = daemon.plan_power_source_change(PowerSource::Battery, true, &cfg);
        assert_eq!(
            plan,
            PowerSourcePlan {
                switch_to:         None,
                reconcile_refresh: false,
                lock_ac_display:   false,
            }
        );
        assert!(!daemon.auto_switch_manual_override);

        // Subsequent plug-in event switches to Balanced normally.
        let plan = daemon.plan_power_source_change(PowerSource::AC, false, &cfg);
        assert_eq!(
            plan,
            PowerSourcePlan {
                switch_to:         Some(Profile::Balanced),
                reconcile_refresh: false,
                lock_ac_display:   true,
            }
        );
    }

    #[test]
    fn desired_refresh_hz_keeps_balanced_rate_while_ac_locked() {
        let cfg = test_config();
        let mut daemon = PowerDaemon::new(Some(1));
        daemon.power_profile = Some(Profile::Battery);
        daemon.ac_display_locked = true;

        // Profile refresh is suppressed while locked, but desired_refresh_hz
        // stays at the Balanced (AC) rate so pre-login retries succeed.
        assert_eq!(daemon.profile_refresh_hz_with(&cfg), None);
        assert_eq!(daemon.desired_refresh_hz_with(&cfg), Some(240));

        daemon.release_ac_display_lock();
        assert_eq!(daemon.profile_refresh_hz_with(&cfg), Some(60));
        assert_eq!(daemon.desired_refresh_hz_with(&cfg), Some(60));
    }
}
