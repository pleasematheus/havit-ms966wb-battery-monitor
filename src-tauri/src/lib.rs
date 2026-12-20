use hidapi::HidApi;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{
    AppHandle, Emitter, Manager, Runtime, State, Window, WindowEvent, Wry,
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
#[cfg(not(windows))]
use tauri_plugin_notification::NotificationExt;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, HICON, ICON_BIG, LR_DEFAULTCOLOR, SendMessageW,
    WM_SETICON,
};

alt_icons::include_icons!();

const VID: u16 = 0x320F;
const WIRED_MOUSE_PID: u16 = 0x222E;
const RECEIVER_PID: u16 = 0x2261;
const USAGE_PAGE: u16 = 0xFF1C;
const USAGE: u16 = 0x0092;
const REPORT_ID: u8 = 0x04;
const READ_COMMAND: u8 = 0x1A;
const BATTERY_STATUS_ROUTE: u8 = 0x02;
const REPORT_LENGTH: usize = 64;
const TRAY_ID: &str = "battery-monitor";
const POLL_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_LOW_BATTERY_THRESHOLD: u8 = 20;
const DEFAULT_HIGH_BATTERY_THRESHOLD: u8 = 80;
const MIN_BATTERY_THRESHOLD: u8 = 5;
const MAX_BATTERY_THRESHOLD: u8 = 100;
const LOW_BATTERY_THRESHOLD_FILE: &str = "low-battery-threshold";

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
enum BatteryStatus {
    Available,
    Sleeping,
    NotFound,
    Busy,
    Error,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BatterySnapshot {
    sequence: u64,
    percentage: Option<u8>,
    last_known_percentage: Option<u8>,
    charging: Option<bool>,
    status: BatteryStatus,
    message: String,
    updated_at: u64,
    last_success_at: Option<u64>,
}

impl BatterySnapshot {
    fn initial() -> Self {
        Self {
            sequence: 0,
            percentage: None,
            last_known_percentage: None,
            charging: None,
            status: BatteryStatus::Sleeping,
            message: "Aguardando a primeira leitura…".into(),
            updated_at: now_ms(),
            last_success_at: None,
        }
    }
}

struct BatteryStore {
    snapshot: Mutex<BatterySnapshot>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl BatteryStore {
    fn new() -> Self {
        Self {
            snapshot: Mutex::new(BatterySnapshot::initial()),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BatteryAlert {
    Low { level: u8, threshold: u8 },
    High { level: u8, threshold: u8 },
}

impl BatteryAlert {
    fn notification(self, charging: Option<bool>) -> (&'static str, String) {
        let (title, level, threshold, advice) = match self {
            Self::Low { level, threshold } => (
                "Bateria baixa do Havit MS966WB",
                level,
                threshold,
                (charging == Some(false)).then_some(" Recarregue-o em breve."),
            ),
            Self::High { level, threshold } => (
                "Carga suficiente do Havit MS966WB",
                level,
                threshold,
                (charging == Some(true)).then_some(" Você já pode desconectar o cabo."),
            ),
        };
        let advice = advice.unwrap_or_default();
        (
            title,
            format!("O mouse chegou a {level}% (limite: {threshold}%).{advice}"),
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ChargingAlert {
    Started,
    Stopped,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
struct NotificationPreferences {
    low_enabled: bool,
    high_enabled: bool,
    charging_started_enabled: bool,
    charging_stopped_enabled: bool,
}

impl Default for NotificationPreferences {
    fn default() -> Self {
        Self {
            low_enabled: true,
            high_enabled: true,
            charging_started_enabled: true,
            charging_stopped_enabled: true,
        }
    }
}

struct BatteryAlertState {
    low_threshold: u8,
    high_threshold: u8,
    low_armed: bool,
    high_armed: bool,
    initialized: bool,
    last_charging: Option<bool>,
    notifications: NotificationPreferences,
}

impl BatteryAlertState {
    fn new(low_threshold: u8, high_threshold: u8) -> Self {
        Self {
            low_threshold,
            high_threshold,
            low_armed: true,
            high_armed: false,
            initialized: false,
            last_charging: None,
            notifications: NotificationPreferences::default(),
        }
    }

    fn observe_charging(&mut self, charging: Option<bool>) -> Option<ChargingAlert> {
        let charging = charging?;
        let previous = self.last_charging.replace(charging);
        match (previous, charging) {
            (Some(false), true) => Some(ChargingAlert::Started),
            (Some(true), false) => Some(ChargingAlert::Stopped),
            _ => None,
        }
    }

    fn observe_notifications(
        &mut self,
        percentage: Option<u8>,
        charging: Option<bool>,
    ) -> (Option<BatteryAlert>, Option<ChargingAlert>) {
        // Atualiza o estado mesmo com avisos desativados para não repetir eventos antigos.
        let battery = self.observe(percentage).filter(|alert| match alert {
            BatteryAlert::Low { .. } => self.notifications.low_enabled,
            BatteryAlert::High { .. } => self.notifications.high_enabled,
        });
        let charging = self.observe_charging(charging).filter(|alert| match alert {
            ChargingAlert::Started => self.notifications.charging_started_enabled,
            ChargingAlert::Stopped => self.notifications.charging_stopped_enabled,
        });
        (battery, charging)
    }

    fn observe(&mut self, percentage: Option<u8>) -> Option<BatteryAlert> {
        let level = percentage?;

        if !self.initialized {
            self.initialized = true;
            self.high_armed = level < self.high_threshold;
        }

        if level <= self.low_threshold {
            self.high_armed = true;
            if self.low_armed {
                self.low_armed = false;
                return Some(BatteryAlert::Low {
                    level,
                    threshold: self.low_threshold,
                });
            }
        }

        if level >= self.high_threshold {
            self.low_armed = true;
            if self.high_armed {
                self.high_armed = false;
                return Some(BatteryAlert::High {
                    level,
                    threshold: self.high_threshold,
                });
            }
        }

        None
    }

    fn settings(&self) -> BatteryAlertSettings {
        BatteryAlertSettings {
            low_threshold: self.low_threshold,
            high_threshold: self.high_threshold,
            notifications: self.notifications,
        }
    }

    fn set_thresholds(&mut self, low_threshold: u8, high_threshold: u8) {
        self.low_threshold = low_threshold;
        self.high_threshold = high_threshold;
        self.low_armed = true;
        self.high_armed = false;
        self.initialized = false;
    }
}

struct BatteryAlertNotifier {
    state: Mutex<BatteryAlertState>,
}

impl BatteryAlertNotifier {
    fn new(settings: BatteryAlertSettings) -> Self {
        let mut state = BatteryAlertState::new(settings.low_threshold, settings.high_threshold);
        state.notifications = settings.notifications;
        Self {
            state: Mutex::new(state),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct BatteryAlertSettings {
    low_threshold: u8,
    high_threshold: u8,
    #[serde(flatten)]
    notifications: NotificationPreferences,
}

struct TrayItems {
    status: MenuItem<Wry>,
}

struct ExecutableIconStore {
    launch_path: std::io::Result<PathBuf>,
    update_lock: tokio::sync::Mutex<()>,
    #[cfg(windows)]
    taskbar_icon: Mutex<Option<isize>>,
}

impl ExecutableIconStore {
    fn new() -> Self {
        Self {
            launch_path: std::env::current_exe(),
            update_lock: tokio::sync::Mutex::new(()),
            #[cfg(windows)]
            taskbar_icon: Mutex::new(None),
        }
    }
}

#[cfg(windows)]
impl Drop for ExecutableIconStore {
    fn drop(&mut self) {
        if let Some(icon) = self.taskbar_icon.get_mut().ok().and_then(Option::take) {
            unsafe {
                DestroyIcon(icon as HICON);
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExecutableIconResult {
    icon: String,
    changed: bool,
}

#[derive(Debug)]
enum ReadFailure {
    Sleeping,
    NotFound,
    Busy,
    Protocol(String),
    Hid(String),
}

#[derive(Clone, Copy)]
struct BatteryReading {
    percentage: u8,
    charging: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn valid_battery_thresholds(low_threshold: u8, high_threshold: u8) -> bool {
    (MIN_BATTERY_THRESHOLD..MAX_BATTERY_THRESHOLD).contains(&low_threshold)
        && (MIN_BATTERY_THRESHOLD..=MAX_BATTERY_THRESHOLD).contains(&high_threshold)
        && low_threshold < high_threshold
}

fn low_battery_threshold_path(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|directory| directory.join(LOW_BATTERY_THRESHOLD_FILE))
        .map_err(|error| format!("não foi possível localizar as configurações: {error}"))
}

fn parse_battery_thresholds(value: &str) -> Option<BatteryAlertSettings> {
    let value = value.trim();
    if value.starts_with('{') {
        let settings: BatteryAlertSettings = serde_json::from_str(value).ok()?;
        return valid_battery_thresholds(settings.low_threshold, settings.high_threshold)
            .then_some(settings);
    }
    let (low_threshold, high_threshold) = match value.split_once(',') {
        Some((low, high)) => (low.trim().parse().ok()?, high.trim().parse().ok()?),
        None => (value.parse().ok()?, DEFAULT_HIGH_BATTERY_THRESHOLD),
    };

    valid_battery_thresholds(low_threshold, high_threshold).then_some(BatteryAlertSettings {
        low_threshold,
        high_threshold,
        notifications: NotificationPreferences::default(),
    })
}

fn default_battery_alert_settings() -> BatteryAlertSettings {
    BatteryAlertSettings {
        low_threshold: DEFAULT_LOW_BATTERY_THRESHOLD,
        high_threshold: DEFAULT_HIGH_BATTERY_THRESHOLD,
        notifications: NotificationPreferences::default(),
    }
}

fn load_battery_alert_settings(app: &AppHandle) -> BatteryAlertSettings {
    let path = match low_battery_threshold_path(app) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("{error}");
            return default_battery_alert_settings();
        }
    };

    match fs::read_to_string(path) {
        Ok(value) => {
            parse_battery_thresholds(&value).unwrap_or_else(default_battery_alert_settings)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            default_battery_alert_settings()
        }
        Err(error) => {
            eprintln!("não foi possível carregar os limites de bateria: {error}");
            default_battery_alert_settings()
        }
    }
}

fn save_battery_alert_settings(
    app: &AppHandle,
    settings: BatteryAlertSettings,
) -> Result<(), String> {
    let path = low_battery_threshold_path(app)?;
    let directory = path
        .parent()
        .ok_or_else(|| "caminho de configurações inválido".to_string())?;
    fs::create_dir_all(directory)
        .map_err(|error| format!("não foi possível criar a pasta de configurações: {error}"))?;
    let value = serde_json::to_string(&settings)
        .map_err(|error| format!("não foi possível preparar as configurações: {error}"))?;
    fs::write(path, value)
        .map_err(|error| format!("não foi possível salvar as notificações: {error}"))
}

fn make_read_request() -> [u8; REPORT_LENGTH] {
    let mut packet = [0_u8; REPORT_LENGTH];
    packet[0] = REPORT_ID;
    packet[3] = READ_COMMAND;
    packet[4] = 6;
    packet[5] = 0;
    packet[6] = 0;
    packet[7] = 0;
    packet[32] = BATTERY_STATUS_ROUTE;

    let checksum: u16 = packet[3..32].iter().map(|value| u16::from(*value)).sum();
    packet[1] = checksum as u8;
    packet[2] = (checksum >> 8) as u8;
    packet
}

fn query_battery() -> Result<BatteryReading, ReadFailure> {
    let api = HidApi::new().map_err(|error| ReadFailure::Hid(error.to_string()))?;
    query_battery_with_fallback(|product_id| query_battery_device(&api, product_id))
}

fn query_battery_with_fallback(
    mut read: impl FnMut(u16) -> Result<BatteryReading, ReadFailure>,
) -> Result<BatteryReading, ReadFailure> {
    match read(WIRED_MOUSE_PID) {
        Ok(reading) => Ok(reading),
        Err(ReadFailure::NotFound) => read(RECEIVER_PID),
        Err(wired_failure) => read(RECEIVER_PID).or(Err(wired_failure)),
    }
}

fn query_battery_device(api: &HidApi, product_id: u16) -> Result<BatteryReading, ReadFailure> {
    let info = api
        .device_list()
        .find(|info| {
            info.vendor_id() == VID
                && info.product_id() == product_id
                && info.usage_page() == USAGE_PAGE
                && info.usage() == USAGE
        })
        .ok_or(ReadFailure::NotFound)?;

    let device = info.open_device(api).map_err(|_| ReadFailure::Busy)?;
    let request = make_read_request();
    let written = device
        .write(&request)
        .map_err(|error| ReadFailure::Hid(error.to_string()))?;
    if written != REPORT_LENGTH {
        return Err(ReadFailure::Protocol(format!(
            "envio incompleto: {written} de {REPORT_LENGTH} bytes"
        )));
    }

    let mut response = [0_u8; REPORT_LENGTH];
    let received = device
        .read_timeout(&mut response, 3_000)
        .map_err(|error| ReadFailure::Hid(error.to_string()))?;
    if received == 0 {
        return Err(ReadFailure::Sleeping);
    }
    if received != REPORT_LENGTH {
        return Err(ReadFailure::Protocol(format!(
            "resposta com {received} bytes; esperados {REPORT_LENGTH}"
        )));
    }
    if response[0] != REPORT_ID {
        return Err(ReadFailure::Protocol(format!(
            "report ID inesperado: 0x{:02X}",
            response[0]
        )));
    }
    if matches!(response[3], 0xFE | 0xFF) || matches!(response[7], 0xFE | 0xFF) {
        return Err(ReadFailure::Sleeping);
    }
    if response[3] != READ_COMMAND {
        return Err(ReadFailure::Protocol(format!(
            "comando inesperado na resposta: 0x{:02X}",
            response[3]
        )));
    }

    let percentage = response[8];
    if percentage > 100 {
        return Err(ReadFailure::Protocol(format!(
            "porcentagem inválida: {percentage}"
        )));
    }
    let charging = match response[9] {
        0 => false,
        1 => true,
        value => {
            return Err(ReadFailure::Protocol(format!(
                "estado de carregamento inválido: 0x{value:02X}"
            )));
        }
    };
    Ok(BatteryReading {
        percentage,
        charging,
    })
}

fn snapshot_from_result(
    previous: &BatterySnapshot,
    result: Result<BatteryReading, ReadFailure>,
) -> BatterySnapshot {
    let sequence = previous.sequence + 1;
    let updated_at = now_ms();
    match result {
        Ok(reading) => BatterySnapshot {
            sequence,
            percentage: Some(reading.percentage),
            last_known_percentage: Some(reading.percentage),
            charging: Some(reading.charging),
            status: BatteryStatus::Available,
            message: "Leitura recebida via USB.".into(),
            updated_at,
            last_success_at: Some(updated_at),
        },
        Err(ReadFailure::Sleeping) => BatterySnapshot {
            sequence,
            percentage: None,
            last_known_percentage: previous.last_known_percentage,
            charging: None,
            status: BatteryStatus::Sleeping,
            message: "O mouse está dormindo ou desligado. Mova-o para atualizar.".into(),
            updated_at,
            last_success_at: previous.last_success_at,
        },
        Err(ReadFailure::NotFound) => BatterySnapshot {
            sequence,
            percentage: None,
            last_known_percentage: previous.last_known_percentage,
            charging: None,
            status: BatteryStatus::NotFound,
            message: "Conecte o mouse pelo cabo USB ou pelo receptor de 2,4 GHz.".into(),
            updated_at,
            last_success_at: previous.last_success_at,
        },
        Err(ReadFailure::Busy) => BatterySnapshot {
            sequence,
            percentage: None,
            last_known_percentage: previous.last_known_percentage,
            charging: None,
            status: BatteryStatus::Busy,
            message: "Interface HID ocupada. Feche o aplicativo oficial da Havit.".into(),
            updated_at,
            last_success_at: previous.last_success_at,
        },
        Err(ReadFailure::Protocol(details)) | Err(ReadFailure::Hid(details)) => BatterySnapshot {
            sequence,
            percentage: None,
            last_known_percentage: previous.last_known_percentage,
            charging: None,
            status: BatteryStatus::Error,
            message: format!("Falha ao consultar a bateria: {details}"),
            updated_at,
            last_success_at: previous.last_success_at,
        },
    }
}

async fn refresh_and_publish(app: AppHandle) -> BatterySnapshot {
    let store = app.state::<BatteryStore>();
    let _refresh_guard = store.refresh_lock.lock().await;
    let result = tauri::async_runtime::spawn_blocking(query_battery)
        .await
        .unwrap_or_else(|error| Err(ReadFailure::Hid(error.to_string())));

    let previous = store.snapshot.lock().unwrap().clone();
    let snapshot = snapshot_from_result(&previous, result);
    *store.snapshot.lock().unwrap() = snapshot.clone();

    update_tray(&app, &snapshot);
    notify_battery_alert(&app, &snapshot);
    let _ = app.emit("battery-updated", snapshot.clone());
    snapshot
}

fn notify_battery_alert(app: &AppHandle, snapshot: &BatterySnapshot) {
    let notifier = app.state::<BatteryAlertNotifier>();
    let (alert, charging_alert) = {
        let mut state = notifier
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.observe_notifications(snapshot.percentage, snapshot.charging)
    };

    if let Some(charging_alert) = charging_alert {
        let (title, body) = match charging_alert {
            ChargingAlert::Started => (
                "Havit MS966WB carregando",
                "O mouse começou a carregar pelo cabo USB.",
            ),
            ChargingAlert::Stopped => (
                "Havit MS966WB na bateria",
                "O mouse saiu do modo de carregamento e está usando a bateria.",
            ),
        };
        show_battery_notification(app, title, body);
    }

    let Some(alert) = alert else {
        return;
    };

    let (title, body) = alert.notification(snapshot.charging);

    show_battery_notification(app, title, &body);
}

#[cfg(windows)]
fn show_battery_notification(app: &AppHandle, title: &str, body: &str) {
    // Use the registered app identity even when running from Cargo's target directory.
    let mut notification = notify_rust::Notification::new();
    notification
        .app_id(&app.config().identifier)
        .summary(title)
        .body(body);

    tauri::async_runtime::spawn_blocking(move || {
        if let Err(error) = notification.show() {
            eprintln!("não foi possível exibir a notificação de bateria: {error}");
        }
    });
}

#[cfg(not(windows))]
fn show_battery_notification(app: &AppHandle, title: &str, body: &str) {
    if let Err(error) = app.notification().builder().title(title).body(body).show() {
        eprintln!("não foi possível exibir a notificação de bateria: {error}");
    }
}

fn tray_label(snapshot: &BatterySnapshot) -> String {
    if let Some(level) = snapshot.percentage {
        let label = if snapshot.charging == Some(true) {
            "Carregando"
        } else {
            "Bateria"
        };
        return format!("{label}: {level}%");
    }

    let status = match snapshot.status {
        BatteryStatus::NotFound => "Dispositivo USB não encontrado",
        BatteryStatus::Busy => "Interface HID ocupada",
        BatteryStatus::Error => "Erro ao ler a bateria",
        BatteryStatus::Sleeping if snapshot.last_known_percentage.is_some() => "Mouse dormindo",
        _ => "Bateria indisponível",
    };
    match snapshot.last_known_percentage {
        Some(level) => format!("{status} · última leitura: {level}%"),
        None => status.into(),
    }
}

fn update_tray(app: &AppHandle, snapshot: &BatterySnapshot) {
    let label = tray_label(snapshot);
    let tray_items = app.state::<TrayItems>();
    let _ = tray_items.status.set_text(&label);

    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let tooltip = format!("Havit MS966WB · {label}");
        let _ = tray.set_tooltip(Some(&tooltip));
        let _ = tray.set_icon(Some(make_battery_icon(
            snapshot.percentage.or(snapshot.last_known_percentage),
            snapshot.percentage.is_some(),
        )));
    }
}

fn make_battery_icon(level: Option<u8>, fresh: bool) -> Image<'static> {
    const SIZE: u32 = 32;
    let mut rgba = vec![0_u8; (SIZE * SIZE * 4) as usize];
    let outline = if fresh {
        [220, 230, 236, 255]
    } else {
        [125, 135, 144, 255]
    };
    let fill = match level {
        Some(0..=20) => [238, 96, 96, 255],
        Some(21..=40) => [236, 190, 75, 255],
        Some(_) if fresh => [76, 224, 146, 255],
        Some(_) => [112, 150, 132, 255],
        None => [92, 103, 112, 255],
    };

    let mut pixel = |x: u32, y: u32, color: [u8; 4]| {
        let index = ((y * SIZE + x) * 4) as usize;
        rgba[index..index + 4].copy_from_slice(&color);
    };

    for x in 3..27 {
        for y in 7..25 {
            if x <= 5 || x >= 24 || y <= 9 || y >= 22 {
                pixel(x, y, outline);
            }
        }
    }
    for x in 27..30 {
        for y in 12..20 {
            pixel(x, y, outline);
        }
    }

    if let Some(level) = level {
        let width = (level as u32 * 16).div_ceil(100);
        for x in 7..(7 + width) {
            for y in 11..21 {
                pixel(x, y, fill);
            }
        }
    }
    Image::new_owned(rgba, SIZE, SIZE)
}

fn show_main_window<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        let _ = window.emit_to("main", "monitor-window-shown", ());
    }
}

fn hide_on_close(window: &Window, event: &WindowEvent) {
    if window.label() == "main"
        && let WindowEvent::CloseRequested { api, .. } = event
    {
        api.prevent_close();
        let _ = window.hide();
    }
}

#[tauri::command]
fn get_cached_battery(state: State<'_, BatteryStore>) -> BatterySnapshot {
    state.snapshot.lock().unwrap().clone()
}

#[tauri::command]
async fn refresh_battery(app: AppHandle) -> BatterySnapshot {
    refresh_and_publish(app).await
}

#[tauri::command]
fn get_battery_alert_settings(state: State<'_, BatteryAlertNotifier>) -> BatteryAlertSettings {
    state
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .settings()
}

#[tauri::command]
fn set_battery_alert_thresholds(
    app: AppHandle,
    state: State<'_, BatteryAlertNotifier>,
    low_threshold: u8,
    high_threshold: u8,
) -> Result<BatteryAlertSettings, String> {
    if !valid_battery_thresholds(low_threshold, high_threshold) {
        return Err(format!(
            "os limites devem ficar entre {MIN_BATTERY_THRESHOLD}% e {MAX_BATTERY_THRESHOLD}%, com o inferior abaixo do superior"
        ));
    }

    let settings = {
        let mut alert = state
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut settings = alert.settings();
        settings.low_threshold = low_threshold;
        settings.high_threshold = high_threshold;
        save_battery_alert_settings(&app, settings)?;
        alert.set_thresholds(low_threshold, high_threshold);
        alert.settings()
    };
    Ok(settings)
}

#[tauri::command]
fn set_battery_notification_preferences(
    app: AppHandle,
    state: State<'_, BatteryAlertNotifier>,
    notifications: NotificationPreferences,
) -> Result<BatteryAlertSettings, String> {
    let mut alert = state
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut settings = alert.settings();
    settings.notifications = notifications;
    save_battery_alert_settings(&app, settings)?;
    alert.notifications = notifications;
    Ok(settings)
}

fn icon_for_level(level: u8) -> AppIcon {
    match level {
        0..=20 => AppIcon::Critical,
        21..=40 => AppIcon::Warning,
        _ => AppIcon::Default,
    }
}

fn icon_from_variant(variant: &str) -> Option<AppIcon> {
    match variant.to_ascii_lowercase().as_str() {
        "default" | "green" => Some(AppIcon::Default),
        "warning" | "yellow" => Some(AppIcon::Warning),
        "critical" | "red" => Some(AppIcon::Critical),
        "galactic" => Some(AppIcon::Galactic),
        "monochrome" => Some(AppIcon::Monochrome),
        "minimalist" => Some(AppIcon::Minimalist),
        "mythic" => Some(AppIcon::Mythic),
        _ => None,
    }
}

#[cfg(windows)]
fn current_executable_icon(path: &Path) -> Result<Option<String>, String> {
    use editpe::{Image, ResourceEntry, ResourceEntryName, constants::RT_RCDATA};

    // Read the marker written by alt-icons from the file at the launch path.
    // A separate --set-icon process can replace that file during this run.
    let image = Image::parse_file(path)
        .map_err(|error| format!("não foi possível consultar o ícone do executável: {error}"))?;
    let data_type = ResourceEntryName::ID(RT_RCDATA.into());
    let state_name = ResourceEntryName::from_string("ALT_ICONS_STATE");
    let neutral_language = ResourceEntryName::ID(0);
    let resource = image
        .resource_directory()
        .and_then(|directory| directory.root().get(data_type))
        .and_then(ResourceEntry::as_table)
        .and_then(|table| table.get(state_name))
        .and_then(ResourceEntry::as_table)
        .and_then(|table| table.get(neutral_language))
        .and_then(ResourceEntry::as_data);
    let Some(resource) = resource else {
        return Ok(None);
    };

    let name = std::str::from_utf8(resource.data()).map_err(|error| error.to_string())?;
    Ok(Some(name.to_owned()))
}

#[cfg(not(windows))]
fn current_executable_icon(_path: &Path) -> Result<Option<String>, String> {
    alt_icons::current_icon().map_err(|error| error.to_string())
}

fn set_executable_icon(path: &Path, desired: AppIcon) -> Result<ExecutableIconResult, String> {
    let current = current_executable_icon(path)?;
    let desired_name = alt_icons::Icon::name(&desired);
    let already_active = current.as_deref() == Some(desired_name)
        || (current.is_none() && desired == AppIcon::Default);

    if !already_active {
        alt_icons::set_icon(desired).map_err(|error| error.to_string())?;
    }

    Ok(ExecutableIconResult {
        icon: desired_name.into(),
        changed: !already_active,
    })
}

#[cfg(windows)]
fn best_ico_image(icon: AppIcon) -> Result<(&'static [u8], i32, i32), String> {
    let bytes = alt_icons::Icon::bytes(&icon);
    if bytes.len() < 6 || u16::from_le_bytes([bytes[2], bytes[3]]) != 1 {
        return Err("arquivo ICO inválido".into());
    }

    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if count == 0 || bytes.len() < 6 + count * 16 {
        return Err("diretório ICO inválido".into());
    }

    let mut best: Option<(&[u8], i32, i32, u64)> = None;
    for index in 0..count {
        let at = 6 + index * 16;
        let width = if bytes[at] == 0 {
            256
        } else {
            i32::from(bytes[at])
        };
        let height = if bytes[at + 1] == 0 {
            256
        } else {
            i32::from(bytes[at + 1])
        };
        let bpp = u16::from_le_bytes([bytes[at + 6], bytes[at + 7]]) as u64;
        let size = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().unwrap()) as usize;
        let end = offset
            .checked_add(size)
            .ok_or_else(|| "entrada ICO inválida".to_string())?;
        if offset < 6 + count * 16 || end > bytes.len() || size == 0 {
            return Err("entrada ICO fora dos limites".into());
        }

        let score = width as u64 * height as u64 * bpp.max(1);
        if best.as_ref().is_none_or(|entry| score > entry.3) {
            best = Some((&bytes[offset..end], width, height, score));
        }
    }

    best.map(|(data, width, height, _)| (data, width, height))
        .ok_or_else(|| "o arquivo ICO não contém imagens".into())
}

#[cfg(windows)]
fn load_native_icon(desired: AppIcon) -> Result<HICON, String> {
    let (data, width, height) = best_ico_image(desired)?;
    let icon = unsafe {
        CreateIconFromResourceEx(
            data.as_ptr(),
            data.len() as u32,
            1,
            0x0003_0000,
            width,
            height,
            LR_DEFAULTCOLOR,
        )
    };
    if icon.is_null() {
        return Err("não foi possível criar o ícone nativo do Windows".into());
    }
    Ok(icon)
}

#[cfg(windows)]
fn set_taskbar_icon(
    window: &tauri::WebviewWindow,
    state: &ExecutableIconStore,
    desired: AppIcon,
) -> Result<(), String> {
    let icon = load_native_icon(desired)?;
    let hwnd = window.hwnd().map_err(|error| error.to_string())?;

    unsafe {
        SendMessageW(hwnd.0 as _, WM_SETICON, ICON_BIG as usize, icon as isize);
    }

    let mut current = state
        .taskbar_icon
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(previous) = current.replace(icon as isize) {
        unsafe {
            DestroyIcon(previous as HICON);
        }
    }
    Ok(())
}

fn set_runtime_icon(
    app: &AppHandle,
    state: &ExecutableIconStore,
    desired: AppIcon,
) -> Result<(), String> {
    let image = Image::from_bytes(alt_icons::Icon::bytes(&desired))
        .map_err(|error| format!("não foi possível decodificar o ícone: {error}"))?;

    if let Some(window) = app.get_webview_window("main") {
        window
            .set_icon(image)
            .map_err(|error| format!("não foi possível atualizar o ícone da janela: {error}"))?;
        #[cfg(windows)]
        set_taskbar_icon(&window, state, desired)?;
    }

    Ok(())
}

fn apply_executable_icon(
    path: &Path,
    automatic: bool,
    level: Option<u8>,
    variant: String,
) -> Result<ExecutableIconResult, String> {
    let desired = match (automatic, level) {
        (false, _) => icon_from_variant(&variant)
            .ok_or_else(|| format!("variante de ícone desconhecida: {variant}"))?,
        (true, Some(level)) => icon_for_level(level),
        (true, None) => {
            let current = current_executable_icon(path)?;
            return Ok(ExecutableIconResult {
                icon: current.unwrap_or_else(|| "Default".into()),
                changed: false,
            });
        }
    };
    set_executable_icon(path, desired)
}

/// Handles the diagnostic `--set-icon` command before the Tauri runtime starts.
/// Returns an exit code when the command was present, or `None` for normal startup.
pub fn handle_icon_cli_command() -> Option<i32> {
    let mut arguments = std::env::args().skip(1);
    if arguments.next().as_deref() != Some("--set-icon") {
        return None;
    }

    let requested = arguments.next().unwrap_or_default();
    let icon = match icon_from_variant(&requested) {
        Some(icon) => icon,
        None => {
            eprintln!(
                "uso: hmbm.exe --set-icon <default|warning|critical|galactic|monochrome|minimalist|mythic>"
            );
            return Some(2);
        }
    };

    let result = std::env::current_exe()
        .map_err(|error| error.to_string())
        .and_then(|path| {
            alt_icons::init().map_err(|error| error.to_string())?;
            set_executable_icon(&path, icon)
        });
    if let Err(error) = result {
        eprintln!("não foi possível trocar o ícone: {error}");
        return Some(1);
    }

    Some(0)
}

#[tauri::command]
async fn set_executable_icon_preference(
    app: AppHandle,
    state: State<'_, ExecutableIconStore>,
    automatic: bool,
    level: Option<u8>,
    variant: String,
) -> Result<ExecutableIconResult, String> {
    let _update_guard = state.update_lock.lock().await;
    let path = state
        .launch_path
        .as_ref()
        .map_err(|error| error.to_string())?
        .clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        apply_executable_icon(&path, automatic, level, variant)
    })
    .await
    .map_err(|error| error.to_string())??;
    let desired = icon_from_variant(&result.icon)
        .ok_or_else(|| format!("variante de ícone desconhecida: {}", result.icon))?;
    set_runtime_icon(&app, &state, desired)?;
    Ok(result)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let executable_icon_store = ExecutableIconStore::new();
    if let Err(error) = alt_icons::init() {
        eprintln!("não foi possível limpar uma troca anterior de ícone: {error}");
    }

    let start_hidden = std::env::args().any(|argument| argument == "--autostart");

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(
            |app, _arguments, _cwd| {
                show_main_window(app);
            },
        ))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .plugin(tauri_plugin_notification::init())
        .manage(BatteryStore::new())
        .manage(executable_icon_store)
        .invoke_handler(tauri::generate_handler![
            get_cached_battery,
            refresh_battery,
            get_battery_alert_settings,
            set_battery_alert_thresholds,
            set_battery_notification_preferences,
            set_executable_icon_preference
        ])
        .setup(move |app| {
            let settings = load_battery_alert_settings(app.handle());
            app.manage(BatteryAlertNotifier::new(settings));

            let status = MenuItem::with_id(
                app,
                "battery-status",
                "Consultando a bateria…",
                false,
                None::<&str>,
            )?;
            let open = MenuItem::with_id(app, "open", "Abrir monitor", true, None::<&str>)?;
            let refresh = MenuItem::with_id(app, "refresh", "Atualizar agora", true, None::<&str>)?;
            let separator = PredefinedMenuItem::separator(app)?;
            let quit = MenuItem::with_id(app, "quit", "Sair", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&status, &open, &refresh, &separator, &quit])?;

            app.manage(TrayItems {
                status: status.clone(),
            });

            TrayIconBuilder::with_id(TRAY_ID)
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("Havit MS966WB · consultando bateria…")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "open" => show_main_window(app),
                    "refresh" => {
                        let handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            refresh_and_publish(handle).await;
                        });
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                })
                .build(app)?;

            if start_hidden && let Some(window) = app.get_webview_window("main") {
                let _ = window.hide();
            }

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    refresh_and_publish(handle.clone()).await;
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
            });
            Ok(())
        })
        .on_window_event(hide_on_close)
        .run(tauri::generate_context!())
        .expect("erro ao executar o Havit MS966WB Battery Monitor");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_matches_the_validated_battery_query() {
        let packet = make_read_request();
        assert_eq!(&packet[..8], &[0x04, 0x20, 0x00, 0x1A, 0x06, 0, 0, 0]);
        assert_eq!(packet[32], 0x02);
        assert_eq!(packet.len(), 64);
    }

    #[test]
    fn battery_query_prefers_the_wired_mouse() {
        let reading = query_battery_with_fallback(|product_id| {
            assert_eq!(product_id, WIRED_MOUSE_PID);
            Ok(BatteryReading {
                percentage: 72,
                charging: true,
            })
        })
        .expect("the wired reading should be returned");

        assert_eq!(reading.percentage, 72);
        assert!(reading.charging);
    }

    #[test]
    fn battery_query_falls_back_to_the_receiver() {
        for failure in [ReadFailure::NotFound, ReadFailure::Busy] {
            let mut attempts = [
                (WIRED_MOUSE_PID, Err(failure)),
                (
                    RECEIVER_PID,
                    Ok(BatteryReading {
                        percentage: 69,
                        charging: false,
                    }),
                ),
            ]
            .into_iter();

            let reading = query_battery_with_fallback(|product_id| {
                let (expected_id, result) = attempts.next().expect("unexpected read attempt");
                assert_eq!(product_id, expected_id);
                result
            })
            .expect("the receiver reading should be returned");

            assert_eq!(reading.percentage, 69);
            assert!(!reading.charging);
        }
    }

    #[test]
    fn battery_query_reports_the_failure_for_the_preferred_connection() {
        let wired_failure = query_battery_with_fallback(|product_id| match product_id {
            WIRED_MOUSE_PID => Err(ReadFailure::Busy),
            RECEIVER_PID => Err(ReadFailure::Sleeping),
            _ => panic!("unexpected product ID"),
        });
        assert!(matches!(wired_failure, Err(ReadFailure::Busy)));

        let receiver_failure = query_battery_with_fallback(|product_id| match product_id {
            WIRED_MOUSE_PID => Err(ReadFailure::NotFound),
            RECEIVER_PID => Err(ReadFailure::Sleeping),
            _ => panic!("unexpected product ID"),
        });
        assert!(matches!(receiver_failure, Err(ReadFailure::Sleeping)));
    }

    #[test]
    fn executable_icon_follows_battery_bands() {
        assert_eq!(icon_for_level(0), AppIcon::Critical);
        assert_eq!(icon_for_level(20), AppIcon::Critical);
        assert_eq!(icon_for_level(21), AppIcon::Warning);
        assert_eq!(icon_for_level(40), AppIcon::Warning);
        assert_eq!(icon_for_level(41), AppIcon::Default);
        assert_eq!(icon_for_level(100), AppIcon::Default);
    }

    #[test]
    fn battery_alerts_fire_once_per_full_cycle() {
        let mut state = BatteryAlertState::new(
            DEFAULT_LOW_BATTERY_THRESHOLD,
            DEFAULT_HIGH_BATTERY_THRESHOLD,
        );

        assert_eq!(state.observe(None), None);
        assert_eq!(state.observe(Some(50)), None);
        assert_eq!(
            state.observe(Some(DEFAULT_HIGH_BATTERY_THRESHOLD)),
            Some(BatteryAlert::High {
                level: DEFAULT_HIGH_BATTERY_THRESHOLD,
                threshold: DEFAULT_HIGH_BATTERY_THRESHOLD,
            })
        );
        assert_eq!(state.observe(Some(100)), None);
        assert_eq!(state.observe(Some(50)), None);
        assert_eq!(
            state.observe(Some(DEFAULT_LOW_BATTERY_THRESHOLD)),
            Some(BatteryAlert::Low {
                level: DEFAULT_LOW_BATTERY_THRESHOLD,
                threshold: DEFAULT_LOW_BATTERY_THRESHOLD,
            })
        );
        assert_eq!(state.observe(Some(10)), None);
        assert_eq!(
            state.observe(Some(DEFAULT_HIGH_BATTERY_THRESHOLD)),
            Some(BatteryAlert::High {
                level: DEFAULT_HIGH_BATTERY_THRESHOLD,
                threshold: DEFAULT_HIGH_BATTERY_THRESHOLD,
            })
        );
    }

    #[test]
    fn high_battery_alert_needs_a_lower_observation_first() {
        let mut state = BatteryAlertState::new(20, 80);

        assert_eq!(state.observe(Some(90)), None);
        assert_eq!(state.observe(Some(80)), None);
        assert_eq!(
            state.observe(Some(20)),
            Some(BatteryAlert::Low {
                level: 20,
                threshold: 20
            })
        );
        assert_eq!(state.observe(Some(79)), None);
        assert_eq!(
            state.observe(Some(82)),
            Some(BatteryAlert::High {
                level: 82,
                threshold: 80
            })
        );
    }

    #[test]
    fn charging_alert_fires_once_for_each_transition() {
        let mut state = BatteryAlertState::new(20, 80);

        assert_eq!(state.observe_charging(Some(false)), None);
        assert_eq!(
            state.observe_charging(Some(true)),
            Some(ChargingAlert::Started)
        );
        assert_eq!(state.observe_charging(Some(true)), None);
        assert_eq!(
            state.observe_charging(Some(false)),
            Some(ChargingAlert::Stopped)
        );
        assert_eq!(state.observe_charging(Some(false)), None);
        assert_eq!(
            state.observe_charging(Some(true)),
            Some(ChargingAlert::Started)
        );
    }

    #[test]
    fn unavailable_readings_do_not_reset_the_charging_alert() {
        let mut state = BatteryAlertState::new(20, 80);

        assert_eq!(state.observe_charging(None), None);
        assert_eq!(state.observe_charging(Some(false)), None);
        assert_eq!(state.observe_charging(None), None);
        assert_eq!(
            state.observe_charging(Some(true)),
            Some(ChargingAlert::Started)
        );
        assert_eq!(state.observe_charging(None), None);
        assert_eq!(state.observe_charging(Some(true)), None);
        assert_eq!(state.observe_charging(None), None);
        assert_eq!(
            state.observe_charging(Some(false)),
            Some(ChargingAlert::Stopped)
        );
    }

    #[test]
    fn starting_the_monitor_while_charging_does_not_report_a_new_cycle() {
        let mut state = BatteryAlertState::new(20, 80);

        assert_eq!(state.observe_charging(Some(true)), None);
        assert_eq!(state.observe_charging(Some(true)), None);
        assert_eq!(
            state.observe_charging(Some(false)),
            Some(ChargingAlert::Stopped)
        );
        assert_eq!(
            state.observe_charging(Some(true)),
            Some(ChargingAlert::Started)
        );
    }

    #[test]
    fn charging_alert_is_independent_of_threshold_alerts_and_settings() {
        let mut state = BatteryAlertState::new(20, 80);

        assert_eq!(state.observe(Some(50)), None);
        assert_eq!(state.observe_charging(Some(false)), None);
        assert_eq!(
            state.observe(Some(80)),
            Some(BatteryAlert::High {
                level: 80,
                threshold: 80,
            })
        );
        assert_eq!(
            state.observe_charging(Some(true)),
            Some(ChargingAlert::Started)
        );
        state.set_thresholds(25, 85);
        assert_eq!(state.observe_charging(Some(true)), None);
        assert_eq!(
            state.observe_charging(Some(false)),
            Some(ChargingAlert::Stopped)
        );
        assert_eq!(
            state.observe_charging(Some(true)),
            Some(ChargingAlert::Started)
        );
    }

    #[test]
    fn disabled_notifications_do_not_replay_when_enabled() {
        let mut state = BatteryAlertState::new(20, 80);
        state.notifications = NotificationPreferences {
            low_enabled: false,
            high_enabled: false,
            charging_started_enabled: false,
            charging_stopped_enabled: false,
        };
        assert_eq!(
            state.observe_notifications(Some(50), Some(false)),
            (None, None)
        );
        assert_eq!(
            state.observe_notifications(Some(80), Some(true)),
            (None, None)
        );
        assert_eq!(
            state.observe_notifications(Some(20), Some(false)),
            (None, None)
        );
        state.notifications = NotificationPreferences::default();
        assert_eq!(
            state.observe_notifications(Some(20), Some(false)),
            (None, None)
        );
        assert_eq!(
            state.observe_notifications(Some(80), Some(true)),
            (
                Some(BatteryAlert::High {
                    level: 80,
                    threshold: 80
                }),
                Some(ChargingAlert::Started)
            ),
        );
    }

    #[test]
    fn each_notification_can_be_disabled_independently() {
        for disabled in 0..4 {
            let mut state = BatteryAlertState::new(20, 80);
            match disabled {
                0 => state.notifications.low_enabled = false,
                1 => state.notifications.high_enabled = false,
                2 => state.notifications.charging_started_enabled = false,
                _ => state.notifications.charging_stopped_enabled = false,
            }
            state.observe_notifications(Some(50), Some(false));
            let (high, start) = state.observe_notifications(Some(80), Some(true));
            assert_eq!(high.is_some(), disabled != 1);
            assert_eq!(start.is_some(), disabled != 2);
            let (low, stop) = state.observe_notifications(Some(20), Some(false));
            assert_eq!(low.is_some(), disabled != 0);
            assert_eq!(stop.is_some(), disabled != 3);
        }
    }

    #[test]
    fn notification_settings_round_trip_and_migrate_legacy_files() {
        let mut settings = parse_battery_thresholds("25,85").unwrap();
        assert_eq!(settings.notifications, NotificationPreferences::default());
        settings.notifications.low_enabled = false;
        settings.notifications.charging_stopped_enabled = false;
        let saved = serde_json::to_string(&settings).unwrap();
        assert_eq!(parse_battery_thresholds(&saved), Some(settings));
        let old_json = r#"{"lowThreshold":25,"highThreshold":85}"#;
        assert_eq!(
            parse_battery_thresholds(old_json).unwrap().notifications,
            NotificationPreferences::default()
        );
        assert_eq!(
            parse_battery_thresholds(r#"{"lowThreshold":85,"highThreshold":25}"#),
            None
        );
        assert_eq!(
            parse_battery_thresholds(
                r#"{"lowThreshold":25,"highThreshold":85,"lowEnabled":"false"}"#
            ),
            None
        );
        assert_eq!(parse_battery_thresholds("{"), None);
    }

    #[test]
    fn tray_label_reports_charging_only_for_a_current_reading() {
        let charging = snapshot_from_result(
            &BatterySnapshot::initial(),
            Ok(BatteryReading {
                percentage: 65,
                charging: true,
            }),
        );
        assert_eq!(tray_label(&charging), "Carregando: 65%");
        let battery = snapshot_from_result(
            &charging,
            Ok(BatteryReading {
                percentage: 65,
                charging: false,
            }),
        );
        assert_eq!(tray_label(&battery), "Bateria: 65%");
        let sleeping = snapshot_from_result(&charging, Err(ReadFailure::Sleeping));
        assert_eq!(
            tray_label(&sleeping),
            "Mouse dormindo · última leitura: 65%"
        );
    }

    #[test]
    fn configured_thresholds_are_validated_and_legacy_settings_are_migrated() {
        assert!(valid_battery_thresholds(5, 100));
        assert!(valid_battery_thresholds(45, 50));
        assert!(!valid_battery_thresholds(0, 80));
        assert!(!valid_battery_thresholds(80, 80));
        assert!(!valid_battery_thresholds(90, 80));

        let legacy = parse_battery_thresholds("35").expect("legacy threshold should load");
        assert_eq!(legacy.low_threshold, 35);
        assert_eq!(legacy.high_threshold, DEFAULT_HIGH_BATTERY_THRESHOLD);

        let current = parse_battery_thresholds("25,85").expect("threshold pair should load");
        assert_eq!(current.low_threshold, 25);
        assert_eq!(current.high_threshold, 85);
    }

    #[test]
    fn battery_snapshot_exposes_the_charging_state() {
        let previous = BatterySnapshot::initial();
        let charging = snapshot_from_result(
            &previous,
            Ok(BatteryReading {
                percentage: 90,
                charging: true,
            }),
        );

        assert_eq!(charging.sequence, 1);
        assert_eq!(charging.percentage, Some(90));
        assert_eq!(charging.charging, Some(true));

        let unavailable = snapshot_from_result(&charging, Err(ReadFailure::Sleeping));
        assert_eq!(unavailable.sequence, 2);
        assert_eq!(unavailable.percentage, None);
        assert_eq!(unavailable.last_known_percentage, Some(90));
        assert_eq!(unavailable.charging, None);
    }

    #[test]
    fn tray_reports_the_read_failure_alongside_the_last_percentage() {
        let previous = snapshot_from_result(
            &BatterySnapshot::initial(),
            Ok(BatteryReading {
                percentage: 60,
                charging: false,
            }),
        );
        for (failure, expected_status) in [
            (ReadFailure::Sleeping, "Mouse dormindo"),
            (ReadFailure::NotFound, "Dispositivo USB não encontrado"),
            (ReadFailure::Busy, "Interface HID ocupada"),
            (
                ReadFailure::Hid("falha de teste".into()),
                "Erro ao ler a bateria",
            ),
        ] {
            let snapshot = snapshot_from_result(&previous, Err(failure));
            assert_eq!(
                tray_label(&snapshot),
                format!("{expected_status} · última leitura: 60%")
            );
        }
    }

    #[test]
    fn battery_notification_advice_matches_the_charging_state() {
        for charging in [Some(true), Some(false), None] {
            let (_, high) = BatteryAlert::High {
                level: 82,
                threshold: 80,
            }
            .notification(charging);
            let (_, low) = BatteryAlert::Low {
                level: 18,
                threshold: 20,
            }
            .notification(charging);

            assert!(high.contains("82%"));
            assert_eq!(high.contains("desconectar o cabo"), charging == Some(true));
            assert!(low.contains("18%"));
            assert_eq!(low.contains("Recarregue-o"), charging == Some(false));
        }
    }

    #[test]
    fn executable_icon_variants_are_resolved_by_name() {
        assert_eq!(icon_from_variant("default"), Some(AppIcon::Default));
        assert_eq!(icon_from_variant("galactic"), Some(AppIcon::Galactic));
        assert_eq!(icon_from_variant("monochrome"), Some(AppIcon::Monochrome));
        assert_eq!(icon_from_variant("minimalist"), Some(AppIcon::Minimalist));
        assert_eq!(icon_from_variant("mythic"), Some(AppIcon::Mythic));
        assert_eq!(icon_from_variant("unknown"), None);
    }

    #[test]
    fn executable_icons_can_be_used_by_the_running_window() {
        for icon in AppIcon::ALL {
            let image = Image::from_bytes(alt_icons::Icon::bytes(icon))
                .expect("every embedded .ico should decode as a Tauri image");
            assert!(image.width() > 0);
            assert!(image.height() > 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn executable_icons_can_be_loaded_as_native_windows_icons() {
        for desired in AppIcon::ALL {
            let icon = load_native_icon(*desired)
                .expect("every embedded .ico should create a native Windows icon");
            unsafe {
                DestroyIcon(icon);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "rewrites this test executable's Windows icon"]
    fn swaps_executable_icon_and_restores_the_default() {
        let executable = std::env::current_exe().expect("the test executable path should be known");
        alt_icons::init().expect("leftovers from an earlier icon swap should be cleaned");

        const CHILD_FLAG: &str = "HMBM_TEST_SWAP_EXECUTABLE_ICON";
        if std::env::var(CHILD_FLAG).as_deref() == Ok("1") {
            alt_icons::set_icon(AppIcon::Mythic)
                .expect("a separate process should be able to change the executable icon");
            return;
        }

        let warning = apply_executable_icon(&executable, true, Some(30), "default".into())
            .expect("the warning icon should be applied to the test executable");
        assert_eq!(warning.icon, "Warning");
        assert_eq!(
            current_executable_icon(&executable).expect("the active icon should be readable"),
            Some("Warning".into())
        );

        for (variant, expected) in [
            ("galactic", "Galactic"),
            ("monochrome", "Monochrome"),
            ("minimalist", "Minimalist"),
            ("mythic", "Mythic"),
        ] {
            let applied = apply_executable_icon(&executable, false, None, variant.into())
                .expect("the manual icon should be applied to the test executable");
            assert_eq!(applied.icon, expected);
            assert_eq!(
                current_executable_icon(&executable).expect("the manual icon should be readable"),
                Some(expected.into())
            );
        }

        let default = apply_executable_icon(&executable, false, None, "default".into())
            .expect("the default icon should be restored on the test executable");
        assert_eq!(default.icon, "Default");
        assert_eq!(
            current_executable_icon(&executable).expect("the restored icon should be readable"),
            Some("Default".into())
        );

        let child = std::process::Command::new(&executable)
            .args([
                "--exact",
                "tests::swaps_executable_icon_and_restores_the_default",
                "--ignored",
            ])
            .env(CHILD_FLAG, "1")
            .output()
            .expect("the second process should run");
        assert!(
            child.status.success(),
            "the second process failed: {} {}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        assert_eq!(
            current_executable_icon(&executable).expect("the icon on disk should be readable"),
            Some("Mythic".into())
        );
        let restored = apply_executable_icon(&executable, false, None, "default".into())
            .expect("the original process should restore the default icon after an external swap");
        assert!(restored.changed);
        assert_eq!(
            current_executable_icon(&executable).expect("the restored icon should be readable"),
            Some("Default".into())
        );
    }

    #[test]
    #[ignore = "requires a connected and awake Havit MS966WB"]
    fn reads_battery_from_real_hardware() {
        let reading = query_battery().expect("could not read the connected mouse battery");
        println!(
            "Havit MS966WB battery: {}% · charging: {}",
            reading.percentage, reading.charging
        );
    }
}
