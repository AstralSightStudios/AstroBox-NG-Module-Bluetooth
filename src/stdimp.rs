// TODO: 等待蓝牙重构以替换掉这个庞大的转接文件

use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

#[cfg(not(target_os = "android"))]
use bluest::{
    error::ErrorKind as BluestErrorKind, Adapter, AdvertisementData, Characteristic,
    Device as BluestDevice, Service as BluestService,
};

use btclassic_spp::BtclassicSppExt;
use futures_util::{
    future::{AbortHandle, Abortable},
    StreamExt,
};
use frontbridge::runtime::AppHandle;
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use crate::btinterface::{
    BluetoothDevice, BluetoothInterface, ConnectError, ConnectType, DisconnectError, ScanError,
    SendError, SubscribeError, Uuid,
};

const BLE_UUID_KEYWORD_XIAOMI_SERVICE: &str = "0050";
const BLE_UUID_KEYWORD_XIAOMI_SENT: &str = "005f";
const BLE_UUID_KEYWORD_XIAOMI_RECV: &str = "005e";
const BLE_UUID_VIVO_SERVICE: &str = "0000276008c211e190730e8ac72e1011";
const BLE_UUID_VIVO_SENT: &str = "0000276008c211e190730e8ac72e0011";
const BLE_UUID_VIVO_RECV: &str = "0000276008c211e190730e8ac72e0012";
const VIVO_MANUFACTURER_ID: u16 = 2103;

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

#[cfg(not(target_os = "android"))]
static BLE_ADAPTER: tokio::sync::OnceCell<Adapter> = tokio::sync::OnceCell::const_new();

/// 打开通知（写 CCCD）和读服务特征的等待上限。iOS 上这两步碰到需要加密的特征会先弹系统配对
/// 请求，请求要压到用户点完才返回，留够点配对的时间；app 侧的整体连接超时在 iOS 上相应放宽。
#[cfg(all(not(target_os = "android"), target_os = "ios"))]
const BLE_NOTIFY_SETUP_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(all(not(target_os = "android"), not(target_os = "ios")))]
const BLE_NOTIFY_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(all(not(target_os = "android"), target_os = "ios"))]
const BLE_SERVICE_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(all(not(target_os = "android"), not(target_os = "ios")))]
const BLE_SERVICE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// 这次 GATT 操作失败是不是因为系统配对没完成：拒绝配对、配对/加密超时，或者手机还留着设备
/// 已经忘掉的配对信息（CoreBluetooth 的 PeerRemovedPairingInformation 归在 ConnectionFailed）。
/// 这种情况继续发协议包没有意义，应当直接让这次连接失败并提示用户。
#[cfg(not(target_os = "android"))]
fn is_ble_pairing_error(err: &bluest::Error) -> bool {
    use bluest::error::AttError;
    match err.kind() {
        BluestErrorKind::Protocol(att) => matches!(
            att,
            AttError::INSUFFICIENT_AUTHENTICATION
                | AttError::INSUFFICIENT_AUTHORIZATION
                | AttError::INSUFFICIENT_ENCRYPTION
                | AttError::INSUFFICIENT_ENCRYPTION_KEY_SIZE
        ),
        BluestErrorKind::ConnectionFailed => true,
        // CoreBluetooth 把 EncryptionTimedOut 归到 Timeout；其它平台的 GATT 操作超时也会落到这里，
        // 但那时链路同样没法用，按失败处理不会误伤正常连接。
        BluestErrorKind::Timeout => cfg!(any(target_os = "ios", target_os = "macos")),
        _ => false,
    }
}

#[cfg(not(target_os = "android"))]
fn classify_ble_connect_error_parts(kind: BluestErrorKind, message: &str) -> ConnectError {
    use bluest::error::AttError;
    if matches!(
        kind,
        BluestErrorKind::Protocol(
            AttError::INSUFFICIENT_AUTHENTICATION
                | AttError::INSUFFICIENT_AUTHORIZATION
                | AttError::INSUFFICIENT_ENCRYPTION
                | AttError::INSUFFICIENT_ENCRYPTION_KEY_SIZE
        )
    ) {
        return ConnectError::PairingFailed;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("peer removed pairing")
        || lower.contains("pairing")
        || lower.contains("encryption")
        || lower.contains("authentication")
    {
        return ConnectError::PairingFailed;
    }
    if kind == BluestErrorKind::Timeout {
        return ConnectError::TimedOut;
    }
    ConnectError::TargetRejected
}

#[cfg(not(target_os = "android"))]
fn classify_ble_connect_error(err: &bluest::Error) -> ConnectError {
    classify_ble_connect_error_parts(err.kind(), &err.to_string())
}

pub fn init(app: AppHandle) -> tauri::Result<()> {
    app.plugin(btclassic_spp::init())?;
    let _ = APP_HANDLE.set(app);
    Ok(())
}

pub fn normalize_addr_for_dedup(raw: &str) -> String {
    fn is_hex(c: char) -> bool {
        matches!(c, '0'..='9' | 'a'..='f' | 'A'..='F')
    }

    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }

    // CoreBluetooth identifiers are full UUIDs, not the last six bytes of a MAC.
    if s.len() == 36 && s.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) { byte == b'-' } else { byte.is_ascii_hexdigit() }
    }) {
        return s.to_ascii_uppercase();
    }

    let mut hex: String = s.chars().filter(|c: &char| is_hex(*c)).collect();

    if hex.len() >= 12 {
        if hex.len() > 12 {
            hex = hex[hex.len() - 12..].to_string();
        }
        let pairs: Vec<String> = hex
            .as_bytes()
            .chunks(2)
            .map(|ch| std::str::from_utf8(ch).unwrap_or(""))
            .map(|p| p.to_ascii_uppercase())
            .collect();
        return pairs.join(":");
    }

    s.to_ascii_uppercase()
}

pub struct StdImp {
    // Kept for scan selection; connection operations are address-scoped.
    scan_connect_type: ConnectType,

    // The transport for subsequent address-scoped operations is recorded when
    // connect is called. Fallback channels are supplied to connect directly.
    addressed_connect_types: Mutex<HashMap<String, ConnectType>>,
    #[cfg(not(target_os = "android"))]
    addressed_on_connected: Mutex<HashMap<String, Arc<dyn Fn() + Send + Sync + 'static>>>,
    #[cfg(not(target_os = "android"))]
    addressed_ble_sessions: Mutex<HashMap<String, Arc<AddressedBleSession>>>,
    #[cfg(not(target_os = "android"))]
    ble_scanned_devices: Arc<Mutex<HashMap<String, BluestDevice>>>,
    // Scan commands run on blocking workers; serialize transport/session changes.
    scan_operation_lock: Mutex<()>,
    scan_state: Arc<Mutex<Option<ScanSession>>>,
    scan_seq: AtomicUsize,
    scan_results: Arc<Mutex<Vec<BluetoothDevice>>>,
}

impl fmt::Debug for StdImp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdImp")
            .field("scan_connect_type", &self.scan_connect_type)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
struct BleCharacteristicBundle {
    service: Option<Uuid>,
    recv: Option<Uuid>,
    sent: Option<Uuid>,
}

#[cfg(not(target_os = "android"))]
struct AddressedBleSession {
    device: BluestDevice,
    services: Vec<BluestService>,
    chara_cache: Arc<Mutex<HashMap<Uuid, Characteristic>>>,
    char_bundle: BleCharacteristicBundle,
    send_lock: Arc<AsyncMutex<()>>,
    notification_tasks: Mutex<HashMap<Uuid, tauri::async_runtime::JoinHandle<()>>>,
}

#[cfg(not(target_os = "android"))]
impl AddressedBleSession {
    async fn stop_notifications(&self) {
        let tasks = std::mem::take(&mut *self.notification_tasks.lock().unwrap());
        for task in tasks.values() {
            task.abort();
        }
        // Dropping the old notify stream disables the CCCD; finish that before a reconnect.
        for (_, task) in tasks {
            let _ = task.await;
        }
    }
}

#[derive(Debug, Clone)]
struct VivoAdvertisementInfo {
    protocol_version: u8,
    mask: u16,
    product_id: u16,
    mac: String,
}

#[derive(Debug)]
enum ScanSession {
    Spp {
        id: usize,
        abort_handle: AbortHandle,
    },
    #[cfg(target_os = "android")]
    AndroidBle {
        id: usize,
        abort_handle: AbortHandle,
    },
    Ble {
        id: usize,
        cancel_tx: Option<oneshot::Sender<()>>,
        finished_rx: Option<oneshot::Receiver<()>>,
    },
}

impl StdImp {
    pub fn new(connect_type: ConnectType) -> Self {
        Self {
            scan_connect_type: connect_type,
            addressed_connect_types: Mutex::new(HashMap::new()),
            #[cfg(not(target_os = "android"))]
            addressed_on_connected: Mutex::new(HashMap::new()),
            #[cfg(not(target_os = "android"))]
            addressed_ble_sessions: Mutex::new(HashMap::new()),
            #[cfg(not(target_os = "android"))]
            ble_scanned_devices: Arc::new(Mutex::new(HashMap::new())),
            scan_operation_lock: Mutex::new(()),
            scan_state: Arc::new(Mutex::new(None)),
            scan_seq: AtomicUsize::new(0),
            scan_results: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[inline]
    fn app() -> Option<&'static AppHandle> {
        APP_HANDLE.get()
    }

    #[cfg(not(target_os = "android"))]
    async fn ble_adapter() -> Result<&'static Adapter, ConnectError> {
        BLE_ADAPTER.get_or_try_init(|| async {
            let adapter = Adapter::default().await.ok_or(ConnectError::DeviceNotFound)?;
            tokio::time::timeout(Duration::from_secs(10), adapter.wait_available())
                .await
                .map_err(|_| ConnectError::DeviceNotFound)?
                .map_err(|_| ConnectError::DeviceNotFound)?;
            Ok(adapter)
        }).await
    }

    #[cfg(not(target_os = "android"))]
    async fn shutdown_ble_scan(
        cancel_tx: Option<oneshot::Sender<()>>,
        finished_rx: Option<oneshot::Receiver<()>>,
    ) {
        if let Some(tx) = cancel_tx {
            let _ = tx.send(());
        }
        if let Some(rx) = finished_rx {
            let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
        }
    }

    fn uuid_contains(uuid: &Uuid, needle: &str) -> bool {
        let lowered_needle = needle.to_ascii_lowercase();
        let haystack: String = uuid
            .to_string()
            .chars()
            .filter(|c| *c != '-')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        haystack.contains(&lowered_needle)
    }

    fn uuid_compact_eq(uuid: &Uuid, expected: &str) -> bool {
        let haystack: String = uuid
            .to_string()
            .chars()
            .filter(|c| *c != '-')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        haystack == expected.to_ascii_lowercase()
    }

    fn parse_vivo_manufacturer_data(data: &[u8]) -> Option<VivoAdvertisementInfo> {
        if data.len() < 12 || data.first().copied() != Some(0) {
            return None;
        }

        let protocol_version = data[1];
        let mask = u16::from_le_bytes([data[2], data[3]]);
        let product_id = u16::from_le_bytes([data[4], data[5]]);

        let mac_bytes = &data[6..12];
        if mac_bytes.iter().all(|b| *b == 0) {
            return None;
        }

        let mac = mac_bytes
            .iter()
            .map(|b| format!("{:02X}", b))
            .collect::<Vec<_>>()
            .join(":");

        Some(VivoAdvertisementInfo {
            protocol_version,
            mask,
            product_id,
            mac,
        })
    }

    #[cfg(not(target_os = "android"))]
    fn parse_vivo_advertisement(adv_data: &AdvertisementData) -> Option<VivoAdvertisementInfo> {
        let manufacturer = adv_data.manufacturer_data.as_ref()?;
        if manufacturer.company_id != VIVO_MANUFACTURER_ID {
            return None;
        }
        Self::parse_vivo_manufacturer_data(&manufacturer.data)
    }

    fn is_vivo_watch_name(name: &str) -> bool {
        let normalized = name.trim().to_ascii_lowercase();
        (normalized.starts_with("vivo watch") || normalized.starts_with("iqoo watch"))
            && !normalized.is_empty()
    }

    #[cfg(not(target_os = "android"))]
    fn describe_manufacturer_data(adv_data: &AdvertisementData) -> String {
        match adv_data.manufacturer_data.as_ref() {
            Some(manufacturer) => format!(
                "company_id={} data_len={} data={}",
                manufacturer.company_id,
                manufacturer.data.len(),
                Self::hex_preview(&manufacturer.data, 24)
            ),
            None => "manufacturer_data=none".to_string(),
        }
    }

    fn hex_preview(data: &[u8], limit: usize) -> String {
        let mut out = data
            .iter()
            .take(limit)
            .map(|b| format!("{:02X}", b))
            .collect::<Vec<_>>()
            .join(" ");
        if data.len() > limit {
            out.push_str(" ...");
        }
        out
    }

    #[cfg(target_os = "ios")]
    async fn ble_connected_devices(adapter: &Adapter) -> bluest::Result<Vec<BluestDevice>> {
        adapter.connected_devices_with_services(&[
            Uuid::from_u128(0x0000fe95_0000_1000_8000_00805f9b34fb),
            Uuid::from_u128(0x00002760_08c2_11e1_9073_0e8ac72e1011),
        ]).await
    }

    #[cfg(target_os = "ios")]
    async fn ble_probe_connected_device_by_addr(
        &self,
        adapter: &Adapter,
        addr: &str,
    ) -> Option<BluestDevice> {
        let normalized_target = normalize_addr_for_dedup(addr);
        match Self::ble_connected_devices(adapter).await {
            Ok(devices) => {
                for dev in devices {
                    let id = dev.id().to_string();
                    let normalized_id = normalize_addr_for_dedup(&id);
                    if id.eq_ignore_ascii_case(addr)
                        || (!normalized_target.is_empty()
                            && !normalized_id.is_empty()
                            && normalized_id.eq_ignore_ascii_case(&normalized_target))
                    {
                        log::info!(
                            "StdImp::ble_probe_connected_device_by_addr reusing already-connected peripheral: addr={} (matched id={})",
                            addr,
                            id
                        );
                        return Some(dev);
                    }
                }
                None
            }
            Err(err) => {
                log::warn!(
                    "StdImp::ble_probe_connected_device_by_addr failed to query connected devices: {}",
                    err
                );
                None
            }
        }
    }

    #[cfg(target_os = "ios")]
    async fn ble_seed_scan_with_connected(
        &self,
        adapter: &Adapter,
        channel: &tauri::ipc::Channel<BluetoothDevice>,
    ) {
        match Self::ble_connected_devices(adapter).await {
            Ok(devices) => {
                for dev in devices {
                    let addr = dev.id().to_string();
                    let key = normalize_addr_for_dedup(&addr);
                    if key.is_empty() {
                        continue;
                    }

                    let mut cache = self.ble_scanned_devices.lock().unwrap();
                    if cache.contains_key(&addr) {
                        continue;
                    }

                    let name = dev.name().unwrap_or_else(|err| {
                        log::debug!(
                            "StdImp::ble_seed_scan_with_connected failed to read device name for {}: {}",
                            addr,
                            err
                        );
                        String::new()
                    });

                    cache.insert(addr.clone(), dev.clone());
                    drop(cache);

                    self.scan_results.lock().unwrap().push(BluetoothDevice {
                        name: name.clone(),
                        addr: addr.clone(),
                        connect_type: Some(ConnectType::BLE),
                    });

                    if let Err(err) = channel.send(BluetoothDevice {
                        name,
                        addr: addr.clone(),
                        connect_type: Some(ConnectType::BLE),
                    }) {
                        log::debug!(
                            "StdImp::ble_seed_scan_with_connected failed to push connected device {}: {:?}",
                            addr,
                            err
                        );
                    }
                }
            }
            Err(err) => {
                log::warn!(
                    "StdImp::ble_seed_scan_with_connected failed to query connected devices: {}",
                    err
                );
            }
        }
    }
}

impl StdImp {
    fn addressed_key(addr: &str) -> String {
        addr.trim().to_string()
    }

    fn addressed_connect_type(&self, addr: &str) -> Option<ConnectType> {
        self.addressed_connect_types
            .lock()
            .unwrap()
            .get(&Self::addressed_key(addr))
            .copied()
    }

    #[cfg(not(target_os = "android"))]
    async fn build_addressed_ble_session(
        device: BluestDevice,
        services: Vec<BluestService>,
    ) -> Result<Arc<AddressedBleSession>, ConnectError> {
        let mut bundle = BleCharacteristicBundle::default();
        let mut chara_cache = HashMap::new();

        for service in &services {
            let service_uuid = service.uuid();
            let is_xiaomi = Self::uuid_contains(&service_uuid, "fe95");
            let is_vivo = Self::uuid_compact_eq(&service_uuid, BLE_UUID_VIVO_SERVICE);
            if !is_xiaomi && !is_vivo {
                continue;
            }

            let chars = service
                .discover_characteristics()
                .await
                .map_err(|_| ConnectError::TargetRejected)?;
            for characteristic in chars {
                let uuid = characteristic.uuid();
                if is_xiaomi && Self::uuid_contains(&uuid, BLE_UUID_KEYWORD_XIAOMI_RECV) {
                    bundle.recv = Some(uuid);
                } else if is_xiaomi && Self::uuid_contains(&uuid, BLE_UUID_KEYWORD_XIAOMI_SENT) {
                    bundle.sent = Some(uuid);
                } else if is_xiaomi && Self::uuid_contains(&uuid, BLE_UUID_KEYWORD_XIAOMI_SERVICE) {
                    bundle.service = Some(uuid);
                } else if is_vivo && Self::uuid_compact_eq(&uuid, BLE_UUID_VIVO_RECV) {
                    bundle.recv = Some(uuid);
                } else if is_vivo && Self::uuid_compact_eq(&uuid, BLE_UUID_VIVO_SENT) {
                    bundle.sent = Some(uuid);
                }
                chara_cache.insert(uuid, characteristic);
            }
        }

        if bundle.recv.is_none() || bundle.sent.is_none() {
            return Err(ConnectError::TargetRejected);
        }

        Ok(Arc::new(AddressedBleSession {
            device,
            services,
            chara_cache: Arc::new(Mutex::new(chara_cache)),
            char_bundle: bundle,
            send_lock: Arc::new(AsyncMutex::new(())),
            notification_tasks: Mutex::new(HashMap::new()),
        }))
    }

    #[cfg(not(target_os = "android"))]
    async fn addressed_ble_get_or_discover_chara(
        session: &AddressedBleSession,
        uuid: Uuid,
    ) -> Result<Characteristic, SubscribeError> {
        if let Some(chara) = session.chara_cache.lock().unwrap().get(&uuid).cloned() {
            return Ok(chara);
        }

        for service in &session.services {
            let chars = service
                .discover_characteristics()
                .await
                .map_err(|_| SubscribeError::Disconnected)?;
            for chara in chars {
                if chara.uuid() == uuid {
                    session
                        .chara_cache
                        .lock()
                        .unwrap()
                        .insert(uuid, chara.clone());
                    return Ok(chara);
                }
            }
        }
        Err(SubscribeError::BleCharaNotFound)
    }

    #[cfg(not(target_os = "android"))]
    async fn connect_addressed_ble(&self, addr: String, persistent: bool) -> Result<(), ConnectError> {
        let key = Self::addressed_key(&addr);
        let adapter = Self::ble_adapter().await?;

        let old_session = self.addressed_ble_sessions.lock().unwrap().remove(&key);
        if let Some(old_session) = old_session {
            old_session.stop_notifications().await;
            let _ = tokio::time::timeout(
                Duration::from_secs(3), adapter.disconnect_device(&old_session.device),
            ).await;
        }

        let mut device_opt = if cfg!(target_os = "ios") && persistent {
            // Persistent reconnect after a drop/reboot should retrieve a fresh CBPeripheral
            // handle from CoreBluetooth rather than reusing a potentially stale scan cache entry.
            None
        } else {
            self.ble_scanned_devices.lock().unwrap().get(&addr).cloned()
        };

        #[cfg(target_os = "ios")]
        if device_opt.is_none() {
            use serde::Deserialize;
            let id = bluest::DeviceId::deserialize(
                serde::de::value::StrDeserializer::<serde::de::value::Error>::new(&addr),
            );
            if let Ok(id) = id {
                device_opt = adapter.open_device(&id).await.ok();
            }
        }

        #[cfg(target_os = "ios")]
        if device_opt.is_none() {
            device_opt = self
                .ble_probe_connected_device_by_addr(adapter, &addr)
                .await;
            if let Some(device) = &device_opt {
                self.ble_scanned_devices
                    .lock()
                    .unwrap()
                    .insert(addr.clone(), device.clone());
            }
        }

        #[cfg(target_os = "ios")]
        if device_opt.is_none() && persistent {
            device_opt = self.ble_scanned_devices.lock().unwrap().get(&addr).cloned();
        }

        if device_opt.is_none() {
            let mut scan = adapter
                .scan(&[])
                .await
                .map_err(|_| ConnectError::DeviceNotFound)?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
            while let Ok(Some(item)) = tokio::time::timeout_at(deadline, scan.next()).await {
                let raw_id = item.device.id().to_string();
                let vivo_mac = Self::parse_vivo_advertisement(&item.adv_data).map(|info| info.mac);
                if raw_id.eq_ignore_ascii_case(&addr)
                    || vivo_mac.as_ref().is_some_and(|mac| mac.eq_ignore_ascii_case(&addr))
                {
                    let device = item.device.clone();
                    let mut cache = self.ble_scanned_devices.lock().unwrap();
                    cache.insert(raw_id, device.clone());
                    cache.insert(addr.clone(), device.clone());
                    if let Some(mac) = vivo_mac {
                        cache.insert(mac, device.clone());
                    }
                    device_opt = Some(device);
                    break;
                }
            }
        }

        let device = device_opt.ok_or(ConnectError::DeviceNotFound)?;
        // iOS 上一台外设只有一条物理连接、所有 App 共用。连接前就已被系统连着，通常是手机里
        // 别的 App（后台的小米运动健康）占着这条链路，两边会在同一个会话上互相挤掉。
        #[cfg(target_os = "ios")]
        if Self::ble_connected_devices(adapter)
            .await
            .is_ok_and(|devices| devices.iter().any(|other| other.id() == device.id()))
        {
            log::info!("BLE {addr} is already connected by another app on this phone; the link may be shared");
        }

        // Stage 1: Link-layer connect.
        // On iOS persistent auto-reconnect, keep CoreBluetooth's `connectPeripheral:` armed
        // without a short timeout so the OS catches the device as soon as it finishes rebooting
        // and starts advertising; dropping this future cancels the pending request cleanly.
        let connect_res = if persistent && cfg!(target_os = "ios") {
            log::info!("BLE persistent connect armed for {addr}; waiting for peripheral");
            adapter.connect_device(&device).await.map_err(|err| {
                log::warn!("BLE persistent connect failed for {addr}: {err}");
                classify_ble_connect_error(&err)
            })
        } else {
            let connect_timeout = if cfg!(target_os = "ios") {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(20)
            };
            match tokio::time::timeout(connect_timeout, adapter.connect_device(&device)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => {
                    log::warn!("BLE connect failed for {addr}: {err}");
                    Err(classify_ble_connect_error(&err))
                }
                Err(_) => {
                    log::warn!(
                        "BLE connect timed out for {addr} after {}s",
                        connect_timeout.as_secs()
                    );
                    Err(ConnectError::TimedOut)
                }
            }
        };
        if let Err(err) = connect_res {
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                adapter.disconnect_device(&device),
            )
            .await;
            return Err(err);
        }

        // Stage 2: GATT service & characteristic setup (always bounded once LL is connected).
        let setup = tokio::time::timeout(Duration::from_secs(20), async {
            if let Err(err) = device.pair().await {
                log::warn!("BLE pair failed for {addr}: {err}");
            }
            let services = device.discover_services().await.map_err(|err| {
                log::warn!("BLE service discovery failed for {addr}: {err}");
                classify_ble_connect_error(&err)
            })?;
            Self::build_addressed_ble_session(device.clone(), services).await
        })
        .await;
        let session = match setup {
            Ok(Ok(session)) => session,
            Ok(Err(err)) => {
                log::warn!("BLE GATT setup failed for {addr}: {err}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(3),
                    adapter.disconnect_device(&device),
                )
                .await;
                return Err(err);
            }
            Err(_) => {
                log::warn!("BLE GATT setup timed out for {addr}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(3),
                    adapter.disconnect_device(&device),
                )
                .await;
                return Err(ConnectError::TimedOut);
            }
        };
        self.addressed_ble_sessions
            .lock()
            .unwrap()
            .insert(key.clone(), session);

        if let Some(cb) = self
            .addressed_on_connected
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
        {
            cb();
        }
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    async fn addressed_ble_send_many(
        &self,
        addr: String,
        data: Vec<Vec<u8>>,
        characteristic: Option<Uuid>,
    ) -> Result<(), SendError> {
        let key = Self::addressed_key(&addr);
        let session = self
            .addressed_ble_sessions
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or(SendError::Disconnected)?;
        let _send_guard = session.send_lock.lock().await;
        let uuid = characteristic
            .or(session.char_bundle.sent)
            .ok_or(SendError::BleCharaNotFound)?;
        if !session.device.is_connected().await {
            return Err(SendError::Disconnected);
        }
        let chara = Self::addressed_ble_get_or_discover_chara(&session, uuid)
            .await
            .map_err(|err| match err {
                SubscribeError::BleCharaNotFound => SendError::BleCharaNotFound,
                SubscribeError::Disconnected | SubscribeError::PairingFailed => {
                    SendError::Disconnected
                }
            })?;
        for item in data {
            Self::write_without_response_bounded(&chara, &item).await?;
        }
        Ok(())
    }

    /// 有时间上限的无响应写入。
    ///
    /// CoreBluetooth 偶发丢掉「可以继续写」回调（`peripheralIsReadyToSendWriteWithoutResponse`），
    /// bluest 的写入就会一直等下去，`send_lock` 也一直攥着：链路看着还连着，其实再也发不出一个包，
    /// SAR 只能干等超时。苹果平台上每次只等一小段，到点重新进去查 `canSendWriteWithoutResponse`
    /// （回调丢了但标志位已经恢复时，下一次就能写出去）；bluest 在苹果上的这次写入可以安全取消——
    /// 真正调用 `writeValue` 和返回是同一次同步派发，被取消时一定还没写。
    /// 其它平台的写入不保证可取消（取消后可能已经写出去，重写会把一帧拆开的分片写重），
    /// 所以只设一个总上限。超过上限按断链处理，SAR 收到发送失败会重启会话。
    #[cfg(not(target_os = "android"))]
    async fn write_without_response_bounded(
        chara: &Characteristic,
        data: &[u8],
    ) -> Result<(), SendError> {
        const TOTAL_BUDGET: Duration = Duration::from_secs(8);
        #[cfg(any(target_os = "ios", target_os = "macos"))]
        const POLL_SLICE: Duration = Duration::from_millis(80);
        #[cfg(not(any(target_os = "ios", target_os = "macos")))]
        const POLL_SLICE: Duration = TOTAL_BUDGET;

        let deadline = tokio::time::Instant::now() + TOTAL_BUDGET;
        loop {
            let slice_end = (tokio::time::Instant::now() + POLL_SLICE).min(deadline);
            match tokio::time::timeout_at(slice_end, chara.write_without_response(data)).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(err)) => {
                    log::warn!("BLE write failed: {err}");
                    return Err(SendError::Disconnected);
                }
                Err(_) if tokio::time::Instant::now() < deadline => continue,
                Err(_) => {
                    log::warn!(
                        "BLE write did not complete within {}s; treating the link as lost",
                        TOTAL_BUDGET.as_secs()
                    );
                    return Err(SendError::Disconnected);
                }
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    fn addressed_ble_max_send_len(
        &self,
        addr: &str,
        characteristic: Option<Uuid>,
    ) -> Option<usize> {
        let key = Self::addressed_key(addr);
        let session = self
            .addressed_ble_sessions
            .lock()
            .unwrap()
            .get(&key)
            .cloned()?;
        let uuid = characteristic.or(session.char_bundle.sent)?;
        let max_len = tauri::async_runtime::block_on(async {
            Self::addressed_ble_get_or_discover_chara(&session, uuid)
                .await
                .ok()?
                .max_write_len_async()
                .await
                .ok()
        })
        .filter(|len| *len > 0);
        if let Some(len) = max_len {
            log::info!("BLE max_write_len for {addr}: {len}");
        }
        max_len
    }

    #[cfg(not(target_os = "android"))]
    fn addressed_ble_subscribe(
        &self,
        addr: &str,
        cb: Arc<dyn Fn(Result<Vec<u8>, String>) + Send + Sync>,
        characteristic: Option<Uuid>,
    ) -> Result<(), SubscribeError> {
        let key = Self::addressed_key(addr);
        let session = self
            .addressed_ble_sessions
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or(SubscribeError::Disconnected)?;
        let uuid = characteristic
            .or(session.char_bundle.recv)
            .ok_or(SubscribeError::BleCharaNotFound)?;
        tauri::async_runtime::block_on(async move {
            if !session.device.is_connected().await {
                return Err(SubscribeError::Disconnected);
            }
            let chara = Self::addressed_ble_get_or_discover_chara(&session, uuid).await?;
            let old_task = session.notification_tasks.lock().unwrap().remove(&uuid);
            if let Some(task) = old_task {
                task.abort();
                let _ = task.await;
            }
            let (ready_tx, ready_rx) = oneshot::channel();
            let task = tauri::async_runtime::spawn(async move {
                let mut notify = match tokio::time::timeout(BLE_NOTIFY_SETUP_TIMEOUT, chara.notify()).await {
                    Ok(Ok(notify)) => notify,
                    result => {
                        let error = match &result {
                            Ok(Err(err)) if is_ble_pairing_error(err) => SubscribeError::PairingFailed,
                            _ => SubscribeError::Disconnected,
                        };
                        log::warn!("BLE notification setup failed for {uuid}: {}",
                            match result { Ok(Err(err)) => err.to_string(), _ => "timed out".to_string() });
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                if ready_tx.send(Ok(())).is_err() {
                    return;
                }
                while let Some(item) = notify.next().await {
                    match item {
                        Ok(bytes) => cb(Ok(bytes)),
                        Err(err) => {
                            cb(Err(err.to_string()));
                            return;
                        }
                    }
                }
                cb(Err("BLE notification stream ended".to_string()));
            });
            session.notification_tasks.lock().unwrap().insert(uuid, task);
            ready_rx.await.map_err(|_| SubscribeError::Disconnected)??;
            // 读一次小米服务特征。需要加密的读写会让系统先弹配对请求，读请求压到配对结束才回来，
            // 所以这一步同时是「配对没完成就别开始发协议包」的闸门：配对还在等用户点的时候就开始
            // 发 L1/认证包，手环那边要么丢包要么把配对搅掉，连接必然失败，随后的重连又会再弹一次配对。
            // 读失败（包括拒绝了配对）照旧继续往下连：这一步以前一直是尽力而为，有的用户一直不配对
            // 也能正常用，不能因为它把连接判失败。
            if let Some(service_uuid) = session.char_bundle.service {
                if let Ok(service_chara) =
                    Self::addressed_ble_get_or_discover_chara(&session, service_uuid).await
                {
                    match tokio::time::timeout(BLE_SERVICE_PROBE_TIMEOUT, service_chara.read()).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) if is_ble_pairing_error(&err) => {
                            log::warn!(
                                "BLE pairing did not complete while reading {service_uuid}: {err}; continuing unpaired"
                            );
                        }
                        Ok(Err(err)) => {
                            log::warn!("Failed to read Xiaomi service characteristic: {err}");
                        }
                        Err(_) => {
                            log::warn!(
                                "Reading Xiaomi service characteristic timed out after {}s",
                                BLE_SERVICE_PROBE_TIMEOUT.as_secs()
                            );
                        }
                    }
                }
            }
            Ok(())
        })
    }

    #[cfg(not(target_os = "android"))]
    fn disconnect_addressed_ble(&self, addr: &str) -> Result<(), DisconnectError> {
        let key = Self::addressed_key(addr);
        let session = self.addressed_ble_sessions.lock().unwrap().remove(&key);
        self.addressed_on_connected.lock().unwrap().remove(&key);
        #[cfg(target_os = "ios")]
        {
            self.ble_scanned_devices.lock().unwrap().remove(addr);
            self.ble_scanned_devices.lock().unwrap().remove(&key);
        }
        let Some(session) = session else {
            return Ok(());
        };
        tauri::async_runtime::block_on(async {
            session.stop_notifications().await;
            let adapter = Self::ble_adapter()
                .await
                .map_err(|_| DisconnectError::DeviceNotFound)?;
            tokio::time::timeout(Duration::from_secs(3), adapter.disconnect_device(&session.device))
                .await
                .map_err(|_| DisconnectError::DeviceNotFound)?
                .map_err(|_| DisconnectError::DeviceNotFound)
        })
    }
}

impl BluetoothInterface for StdImp {
    fn start_scan(
        &self,
        channel: tauri::ipc::Channel<BluetoothDevice>,
        connect_type: Option<ConnectType>,
    ) -> Result<(), ScanError> {
        let _operation_guard = self.scan_operation_lock.lock().unwrap();
        let scan_connect_type = connect_type.unwrap_or(self.scan_connect_type);
        log::info!(
            "StdImp::start_scan invoked for {:?}; default transport={:?}; current scan_state active={} (linux={})",
            scan_connect_type,
            self.scan_connect_type,
            self.scan_state.lock().unwrap().is_some(),
            cfg!(target_os = "linux")
        );
        match scan_connect_type {
            ConnectType::SPP => {
                let app = Self::app().ok_or(ScanError::AdapterNotFound)?;

                if let Some(session) = {
                    let mut guard = self.scan_state.lock().unwrap();
                    guard.take()
                } {
                    match session {
                        ScanSession::Spp { id, abort_handle } => {
                            let mut guard = self.scan_state.lock().unwrap();
                            *guard = Some(ScanSession::Spp { id, abort_handle });
                            return Ok(());
                        }
                        #[cfg(target_os = "android")]
                        ScanSession::AndroidBle { abort_handle, .. } => {
                            abort_handle.abort();
                            let _ = app.btclassic_spp().stop_ble_scan();
                        }
                        ScanSession::Ble {
                            cancel_tx,
                            finished_rx,
                            ..
                        } => {
                            #[cfg(not(target_os = "android"))]
                            let _ = tauri::async_runtime::block_on(Self::shutdown_ble_scan(
                                cancel_tx,
                                finished_rx,
                            ));
                            #[cfg(target_os = "android")]
                            let _ = (cancel_tx, finished_rx);
                        }
                    }
                }

                // Do not register a session or start polling if native startup fails.
                app.btclassic_spp().start_scan().map_err(|err| {
                    log::warn!("StdImp::start_scan (SPP) failed to start discovery: {err:#}");
                    ScanError::AdapterNotFound
                })?;

                let (abort_reg, session_id) = {
                    let mut guard = self.scan_state.lock().unwrap();
                    let session_id = self
                        .scan_seq
                        .fetch_add(1, Ordering::Relaxed)
                        .wrapping_add(1);
                    let (abort_handle, abort_reg) = AbortHandle::new_pair();
                    *guard = Some(ScanSession::Spp {
                        id: session_id,
                        abort_handle,
                    });
                    (abort_reg, session_id)
                };

                let app_handle = app.clone();
                let scan_state = Arc::clone(&self.scan_state);
                tauri::async_runtime::spawn(async move {
                    let fut = async move {
                        let mut known_addrs = HashSet::<String>::new();
                        loop {
                            let res = match app_handle.btclassic_spp().get_scanned_devices() {
                                Ok(res) => res,
                                Err(err) => {
                                    log::warn!("StdImp::start_scan (SPP) discovery stopped: {err:#}");
                                    break;
                                }
                            };
                            for d in res.ret {
                                let name = d.name.unwrap_or_default();
                                let raw_addr = d.address;
                                let key = normalize_addr_for_dedup(&raw_addr);
                                if key.is_empty() {
                                    continue;
                                }
                                if known_addrs.insert(key) {
                                    let _ = channel.send(BluetoothDevice {
                                        name,
                                        addr: raw_addr,
                                        connect_type: Some(ConnectType::SPP),
                                    });
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(800)).await;
                        }
                    };
                    let _ = Abortable::new(fut, abort_reg).await;
                    let mut guard = scan_state.lock().unwrap();
                    if matches!(
                        guard.as_ref(),
                        Some(ScanSession::Spp { id, .. }) if *id == session_id
                    ) {
                        guard.take();
                    }
                });

                Ok(())
            }

            #[cfg(not(target_os = "android"))]
            ConnectType::BLE => tauri::async_runtime::block_on(async {
                log::info!(
                    "StdImp::start_scan (BLE) preparing new scan session; previous state cleared={}",
                    self.scan_state.lock().unwrap().is_none()
                );
                if let Some(session) = {
                    let mut guard = self.scan_state.lock().unwrap();
                    guard.take()
                } {
                    match session {
                        ScanSession::Spp { abort_handle, .. } => {
                            abort_handle.abort();
                            if let Some(app) = Self::app() {
                                let _ = app.btclassic_spp().stop_scan();
                            }
                        }
                        ScanSession::Ble {
                            cancel_tx,
                            finished_rx,
                            ..
                        } => {
                            #[cfg(not(target_os = "android"))]
                            Self::shutdown_ble_scan(cancel_tx, finished_rx).await;
                            #[cfg(target_os = "android")]
                            let _ = (cancel_tx, finished_rx);
                        }
                    }
                }

                let adapter = Self::ble_adapter()
                    .await
                    .map_err(|_| ScanError::AdapterNotFound)?;

                #[cfg(target_os = "linux")]
                if let Some(app) = Self::app() {
                    log::info!(
                        "StdImp::start_scan (BLE, linux) ensuring btclassic-spp scan stopped before BLE discovery"
                    );
                    if let Err(err) = app.btclassic_spp().stop_scan() {
                        log::info!(
                            "StdImp::start_scan (BLE, linux) pre-emptively stopped SPP scan: {}",
                            err
                        );
                    } else {
                        log::info!(
                            "StdImp::start_scan (BLE, linux) btclassic-spp stop_scan returned success"
                        );
                    }
                }

                self.scan_results.lock().unwrap().clear();
                self.ble_scanned_devices.lock().unwrap().clear();

                #[cfg(target_os = "ios")]
                {
                    self.ble_seed_scan_with_connected(adapter, &channel).await;
                }

                let session_id = self
                    .scan_seq
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                let (cancel_tx, cancel_rx) = oneshot::channel();
                let (finished_tx, finished_rx) = oneshot::channel();

                {
                    let mut guard = self.scan_state.lock().unwrap();
                    *guard = Some(ScanSession::Ble {
                        id: session_id,
                        cancel_tx: Some(cancel_tx),
                        finished_rx: Some(finished_rx),
                    });
                }

                let results = Arc::clone(&self.scan_results);
                let scan_state = Arc::clone(&self.scan_state);
                let channel_clone = channel.clone();
                let scanned_devices = Arc::clone(&self.ble_scanned_devices);
                let adapter_clone = adapter.clone();
                let preknown_addrs: HashSet<String> = self
                    .ble_scanned_devices
                    .lock()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect();

                tauri::async_runtime::spawn(async move {
                    let mut cancel_rx = cancel_rx;
                    let mut finish_tx = Some(finished_tx);
                    let mut known_addrs = preknown_addrs;

                    #[cfg(not(target_os = "android"))]
                    const BLE_SCAN_RETRY_LIMIT: usize = 6;
                    #[cfg(not(target_os = "android"))]
                    const BLE_SCAN_RETRY_BASE_DELAY_MS: u64 = 180;

                    let mut retry_index = 0usize;

                    let mut stream = match adapter_clone.scan(&[]).await {
                        Ok(s) => s,
                        Err(mut err) => loop {
                            #[cfg(not(target_os = "android"))]
                            {
                                let err_kind = err.kind();
                                let err_msg = err.message().to_string();
                                log::info!(
                                    "StdImp::start_scan (BLE) scan attempt {} returned error kind={:?} message='{}'",
                                    retry_index + 1,
                                    err_kind,
                                    err_msg
                                );
                                if err.kind() == BluestErrorKind::AlreadyScanning
                                    && retry_index < BLE_SCAN_RETRY_LIMIT
                                {
                                    retry_index += 1;
                                    let delay = Duration::from_millis(
                                        BLE_SCAN_RETRY_BASE_DELAY_MS * retry_index as u64,
                                    );
                                    log::info!(
                                        "StdImp::start_scan (BLE) discovery already active, retry {} after {:?}",
                                        retry_index,
                                        delay
                                    );
                                    tokio::time::sleep(delay).await;
                                    match adapter_clone.scan(&[]).await {
                                        Ok(stream) => break stream,
                                        Err(next_err) => {
                                            err = next_err;
                                            continue;
                                        }
                                    }
                                }
                            }
                            let attempts = retry_index + 1;
                            log::warn!(
                                "StdImp::start_scan (BLE) failed to start discovery after {} attempt(s): kind={:?}, message='{}', display={}",
                                attempts,
                                err.kind(),
                                err.message(),
                                err
                            );
                            if let Some(tx) = finish_tx.take() {
                                let _ = tx.send(());
                            }
                            let mut guard = scan_state.lock().unwrap();
                            if matches!(
                                guard.as_ref(),
                                Some(ScanSession::Ble { id, .. }) if *id == session_id
                            ) {
                                guard.take();
                            }
                            return;
                        },
                    };

                    loop {
                        tokio::select! {
                            _ = &mut cancel_rx => {
                                break;
                            }
                            maybe_dev = stream.next() => {
                                match maybe_dev {
                                    Some(dev) => {
                                        let name = dev.adv_data.local_name.clone().unwrap_or_else(|| {
                                            dev.device.name().unwrap_or_default().to_string()
                                        });
                                        let raw_addr = dev.device.id().to_string();
                                        let vivo_adv = StdImp::parse_vivo_advertisement(&dev.adv_data);

                                        #[cfg(target_os = "ios")]
                                        let (emit_addr, emit_connect_type) = {
                                            if let Some(info) = &vivo_adv {
                                                log::info!(
                                                    "StdImp::start_scan (BLE) parsed vivo advertisement id={} mac={} product_id={} mask=0x{:04x} protocol={}",
                                                    raw_addr,
                                                    info.mac,
                                                    info.product_id,
                                                    info.mask,
                                                    info.protocol_version
                                                );
                                            }
                                            (raw_addr.clone(), ConnectType::BLE)
                                        };

                                        #[cfg(not(target_os = "ios"))]
                                        let (emit_addr, emit_connect_type) = {
                                            if let Some(info) = vivo_adv {
                                                log::info!(
                                                    "StdImp::start_scan (BLE) parsed vivo advertisement id={} mac={} product_id={} mask=0x{:04x} protocol={}, emitting SPP target",
                                                    raw_addr,
                                                    info.mac,
                                                    info.product_id,
                                                    info.mask,
                                                    info.protocol_version
                                                );
                                                (info.mac, ConnectType::SPP)
                                            } else if Self::is_vivo_watch_name(&name) {
                                                log::warn!(
                                                    "StdImp::start_scan (BLE) saw vivo-like device '{}' id={} but could not parse real MAC from advertisement ({}); emitting BLE fallback target",
                                                    name,
                                                    raw_addr,
                                                    Self::describe_manufacturer_data(&dev.adv_data)
                                                );
                                                (raw_addr.clone(), ConnectType::BLE)
                                            } else {
                                                continue;
                                            }
                                        };

                                        let key = normalize_addr_for_dedup(&emit_addr);
                                        if key.is_empty() {
                                            continue;
                                        }
                                        if known_addrs.insert(key) {
                                            let mut cache = scanned_devices.lock().unwrap();
                                            cache.insert(raw_addr.clone(), dev.device.clone());
                                            if emit_addr != raw_addr {
                                                cache.insert(emit_addr.clone(), dev.device.clone());
                                            }
                                            drop(cache);
                                            results.lock().unwrap().push(BluetoothDevice {
                                                name: name.clone(),
                                                addr: emit_addr.clone(),
                                                connect_type: Some(emit_connect_type),
                                            });
                                            let _ = channel_clone.send(BluetoothDevice {
                                                name,
                                                addr: emit_addr,
                                                connect_type: Some(emit_connect_type),
                                            });
                                        }
                                    }
                                    None => break,
                                }
                            }
                        }
                    }

                    if let Some(tx) = finish_tx.take() {
                        let _ = tx.send(());
                    }

                    let mut guard = scan_state.lock().unwrap();
                    if matches!(
                        guard.as_ref(),
                        Some(ScanSession::Ble { id, .. }) if *id == session_id
                    ) {
                        guard.take();
                    }
                });
                Ok(())
            }),

            #[cfg(target_os = "android")]
            ConnectType::BLE => {
                let app = Self::app().ok_or(ScanError::AdapterNotFound)?;

                if let Some(session) = {
                    let mut guard = self.scan_state.lock().unwrap();
                    guard.take()
                } {
                    match session {
                        ScanSession::Spp { abort_handle, .. } => {
                            abort_handle.abort();
                            let _ = app.btclassic_spp().stop_scan();
                        }
                        ScanSession::AndroidBle { abort_handle, .. } => {
                            abort_handle.abort();
                            let _ = app.btclassic_spp().stop_ble_scan();
                        }
                        ScanSession::Ble { .. } => {}
                    }
                }

                self.scan_results.lock().unwrap().clear();

                let session_id = self
                    .scan_seq
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                let (abort_handle, abort_reg) = AbortHandle::new_pair();
                {
                    let mut guard = self.scan_state.lock().unwrap();
                    *guard = Some(ScanSession::AndroidBle {
                        id: session_id,
                        abort_handle,
                    });
                }

                let app_handle = app.clone();
                let scan_state = Arc::clone(&self.scan_state);
                let results = Arc::clone(&self.scan_results);
                tauri::async_runtime::spawn(async move {
                    let fut = async move {
                        let mut known_addrs = HashSet::<String>::new();
                        loop {
                            if let Ok(res) = app_handle.btclassic_spp().get_ble_scanned_devices() {
                                for d in res.ret {
                                    let name = d.name.unwrap_or_default();
                                    let raw_addr = d.address;
                                    let key = normalize_addr_for_dedup(&raw_addr);
                                    if key.is_empty() {
                                        continue;
                                    }
                                    if known_addrs.insert(key) {
                                        let item = BluetoothDevice {
                                            name,
                                            addr: raw_addr,
                                            connect_type: Some(ConnectType::BLE),
                                        };
                                        results.lock().unwrap().push(item.clone());
                                        let _ = channel.send(item);
                                    }
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(400)).await;
                        }
                    };
                    let _ = Abortable::new(fut, abort_reg).await;
                    let mut guard = scan_state.lock().unwrap();
                    if matches!(
                        guard.as_ref(),
                        Some(ScanSession::AndroidBle { id, .. }) if *id == session_id
                    ) {
                        guard.take();
                    }
                });

                app.btclassic_spp()
                    .start_ble_scan()
                    .map_err(|_| ScanError::AdapterNotFound)?;
                Ok(())
            }
        }
    }

    fn stop_scan(&self) -> Result<Vec<BluetoothDevice>, ScanError> {
        let _operation_guard = self.scan_operation_lock.lock().unwrap();
        let session = {
            let mut guard = self.scan_state.lock().unwrap();
            guard.take()
        };

        let stop_spp_and_collect = |was_scanning: bool| -> Result<Vec<BluetoothDevice>, ScanError> {
            let app = Self::app().ok_or(ScanError::AdapterNotFound)?;
            let spp = app.btclassic_spp();

            if was_scanning {
                let _ = spp.stop_scan().map_err(|_| ScanError::AdapterNotFound)?;
            }

            let result = spp
                .get_scanned_devices()
                .map_err(|_| ScanError::AdapterNotFound)?;

            let mut seen = HashSet::<String>::new();
            let mut out = Vec::new();
            for d in result.ret {
                let name = d.name.unwrap_or_default();
                let raw_addr = d.address;
                let key = normalize_addr_for_dedup(&raw_addr);
                if key.is_empty() {
                    continue;
                }
                if seen.insert(key) {
                    out.push(BluetoothDevice {
                        name,
                        addr: raw_addr,
                        connect_type: Some(ConnectType::SPP),
                    });
                }
            }
            Ok(out)
        };

        #[cfg(target_os = "android")]
        let stop_android_ble_and_collect =
            |was_scanning: bool| -> Result<Vec<BluetoothDevice>, ScanError> {
                let app = Self::app().ok_or(ScanError::AdapterNotFound)?;
                let spp = app.btclassic_spp();

                if was_scanning {
                    let _ = spp
                        .stop_ble_scan()
                        .map_err(|_| ScanError::AdapterNotFound)?;
                }

                let result = spp
                    .get_ble_scanned_devices()
                    .map_err(|_| ScanError::AdapterNotFound)?;

                let mut seen = HashSet::<String>::new();
                let mut out = Vec::new();
                for d in result.ret {
                    let name = d.name.unwrap_or_default();
                    let raw_addr = d.address;
                    let key = normalize_addr_for_dedup(&raw_addr);
                    if key.is_empty() {
                        continue;
                    }
                    if seen.insert(key) {
                        out.push(BluetoothDevice {
                            name,
                            addr: raw_addr,
                            connect_type: Some(ConnectType::BLE),
                        });
                    }
                }
                Ok(out)
            };

        match session {
            Some(ScanSession::Spp { abort_handle, .. }) => {
                abort_handle.abort();
                stop_spp_and_collect(true)
            }
            #[cfg(target_os = "android")]
            Some(ScanSession::AndroidBle { abort_handle, .. }) => {
                abort_handle.abort();
                stop_android_ble_and_collect(true)
            }
            Some(ScanSession::Ble {
                cancel_tx,
                finished_rx,
                ..
            }) => {
                #[cfg(not(target_os = "android"))]
                let _ =
                    tauri::async_runtime::block_on(Self::shutdown_ble_scan(cancel_tx, finished_rx));
                #[cfg(target_os = "android")]
                let _ = (cancel_tx, finished_rx);
                Ok(self.scan_results.lock().unwrap().drain(..).collect())
            }
            None => match self.scan_connect_type {
                ConnectType::SPP => stop_spp_and_collect(false),
                #[cfg(target_os = "android")]
                ConnectType::BLE => stop_android_ble_and_collect(false),
                #[cfg(not(target_os = "android"))]
                ConnectType::BLE => Ok(self.scan_results.lock().unwrap().drain(..).collect()),
            },
        }
    }

    fn connect(
        &self,
        addr: String,
        connect_type: ConnectType,
        spp_fallback_channels: Vec<u8>,
        unpair_before_connect: Option<bool>,
    ) -> Result<(), ConnectError> {
        let key = Self::addressed_key(&addr);
        self.addressed_connect_types
            .lock()
            .unwrap()
            .insert(key, connect_type);
        let fallback_channels = if spp_fallback_channels.is_empty() {
            vec![5, 1]
        } else {
            spp_fallback_channels
                .into_iter()
                .filter(|channel| *channel != 0)
                .collect()
        };
        let fallback_channels = if fallback_channels.is_empty() {
            vec![5, 1]
        } else {
            fallback_channels
        };

        match connect_type {
            ConnectType::SPP => {
                let app = Self::app().ok_or(ConnectError::DeviceNotFound)?;
                let remove_bond = unpair_before_connect.unwrap_or(false);
                app.btclassic_spp()
                    .connect(&addr, remove_bond, &fallback_channels)
                    .map_err(|_| ConnectError::DeviceNotFound)
                    .and_then(|result| {
                        #[cfg(target_os = "android")]
                        if result.pairing_failed {
                            return Err(ConnectError::PairingFailed);
                        }
                        if result.ret {
                            Ok(())
                        } else {
                            Err(ConnectError::TargetRejected)
                        }
                    })
            }
            #[cfg(not(target_os = "android"))]
            ConnectType::BLE => {
                tauri::async_runtime::block_on(self.connect_addressed_ble(addr, false))
            }
            #[cfg(target_os = "android")]
            ConnectType::BLE => {
                let app = Self::app().ok_or(ConnectError::DeviceNotFound)?;
                app.btclassic_spp()
                    .connect_ble(&addr)
                    .map_err(|_| ConnectError::DeviceNotFound)
                    .and_then(|result| {
                        if result.ret {
                            Ok(())
                        } else {
                            Err(ConnectError::TargetRejected)
                        }
                    })
            }
        }
    }

    fn connect_async(
        &self,
        addr: String,
        connect_type: ConnectType,
        spp_fallback_channels: Vec<u8>,
        unpair_before_connect: Option<bool>,
        persistent: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ConnectError>> + Send + '_>>
    {
        let key = Self::addressed_key(&addr);
        self.addressed_connect_types
            .lock()
            .unwrap()
            .insert(key, connect_type);
        let fallback_channels = if spp_fallback_channels.is_empty() {
            vec![5, 1]
        } else {
            spp_fallback_channels
                .into_iter()
                .filter(|channel| *channel != 0)
                .collect()
        };
        let fallback_channels = if fallback_channels.is_empty() {
            vec![5, 1]
        } else {
            fallback_channels
        };

        match connect_type {
            #[cfg(not(target_os = "android"))]
            ConnectType::BLE => Box::pin(self.connect_addressed_ble(addr, persistent)),
            ConnectType::SPP => Box::pin(async move {
                let app = Self::app().ok_or(ConnectError::DeviceNotFound)?;
                let remove_bond = unpair_before_connect.unwrap_or(false);
                tokio::task::spawn_blocking(move || {
                    app.btclassic_spp()
                        .connect(&addr, remove_bond, &fallback_channels)
                        .map_err(|_| ConnectError::DeviceNotFound)
                        .and_then(|result| {
                            #[cfg(target_os = "android")]
                            if result.pairing_failed {
                                return Err(ConnectError::PairingFailed);
                            }
                            if result.ret {
                                Ok(())
                            } else {
                                Err(ConnectError::TargetRejected)
                            }
                        })
                })
                .await
                .map_err(|_| ConnectError::TargetRejected)?
            }),
            #[cfg(target_os = "android")]
            ConnectType::BLE => Box::pin(async move {
                let _ = persistent;
                let app = Self::app().ok_or(ConnectError::DeviceNotFound)?;
                tokio::task::spawn_blocking(move || {
                    app.btclassic_spp()
                        .connect_ble(&addr)
                        .map_err(|_| ConnectError::DeviceNotFound)
                        .and_then(|result| {
                            if result.ret {
                                Ok(())
                            } else {
                                Err(ConnectError::TargetRejected)
                            }
                        })
                })
                .await
                .map_err(|_| ConnectError::TargetRejected)?
            }),
        }
    }

    fn set_on_connected_listener(
        &self,
        addr: &str,
        connect_type: ConnectType,
        cb: Arc<dyn Fn() + Send + Sync + 'static>,
    ) {
        let key = Self::addressed_key(addr);
        self.addressed_connect_types
            .lock()
            .unwrap()
            .insert(key.clone(), connect_type);
        match connect_type {
            ConnectType::SPP => {
                if let Some(app) = Self::app() {
                    let cb2 = cb.clone();
                    let _ = app.btclassic_spp().on_connected(addr, move || {
                        (cb2)();
                    });
                }
            }
            #[cfg(not(target_os = "android"))]
            ConnectType::BLE => {
                self.addressed_on_connected
                    .lock()
                    .unwrap()
                    .insert(key, cb);
            }
            #[cfg(target_os = "android")]
            ConnectType::BLE => {
                if let Some(app) = Self::app() {
                    let cb2 = cb.clone();
                    let _ = app.btclassic_spp().on_connected(addr, move || {
                        (cb2)();
                    });
                }
            }
        }
    }

    fn max_send_len(&self, addr: &str, characteristic: Option<Uuid>) -> Option<usize> {
        match self.addressed_connect_type(addr)? {
            ConnectType::SPP => Self::app()?
                .btclassic_spp()
                .get_max_send_len(addr)
                .ok()
                .flatten()
                .filter(|len| *len > 0),
            #[cfg(not(target_os = "android"))]
            ConnectType::BLE => self.addressed_ble_max_send_len(addr, characteristic),
            #[cfg(target_os = "android")]
            ConnectType::BLE => Self::app()?
                .btclassic_spp()
                .get_ble_max_send_len(addr)
                .ok()
                .flatten()
                .filter(|len| *len > 0),
        }
    }

    fn send(
        &self,
        addr: &str,
        data: Vec<u8>,
        characteristic: Option<Uuid>,
    ) -> Result<(), SendError> {
        match self
            .addressed_connect_type(addr)
            .ok_or(SendError::Disconnected)?
        {
            ConnectType::SPP => Self::app()
                .ok_or(SendError::Disconnected)?
                .btclassic_spp()
                .send(addr, &data)
                .map_err(|_| SendError::Disconnected),
            #[cfg(not(target_os = "android"))]
            ConnectType::BLE => tauri::async_runtime::block_on(self.addressed_ble_send_many(
                addr.to_string(),
                vec![data],
                characteristic,
            )),
            // BLE 会话在 Kotlin 侧是 GATT，没有 SPP 的 socket/发送 actor：走 `send` 永远返回
            // 「not connected」，安卓上 BLE 设备（vivo、只开 BLE 的小米设备）一个包都发不出去。
            // ab4baf5 按地址拆会话时把这里误改成了 `send`。
            #[cfg(target_os = "android")]
            ConnectType::BLE => Self::app()
                .ok_or(SendError::Disconnected)?
                .btclassic_spp()
                .send_ble(addr, &data)
                .map_err(|_| SendError::Disconnected),
        }
    }

    fn send_async(
        &self,
        addr: &str,
        data: Vec<u8>,
        characteristic: Option<Uuid>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SendError>> + Send + '_>>
    {
        #[cfg(not(target_os = "android"))]
        if self.addressed_connect_type(addr) == Some(ConnectType::BLE) {
            return Box::pin(self.addressed_ble_send_many(
                addr.to_string(),
                vec![data],
                characteristic,
            ));
        }
        if self.addressed_connect_type(addr) == Some(ConnectType::SPP) {
            let addr = addr.to_owned();
            return Box::pin(async move {
                let app = Self::app().ok_or(SendError::Disconnected)?;
                tokio::task::spawn_blocking(move || {
                    app.btclassic_spp()
                        .send(&addr, &data)
                        .map_err(|_| SendError::Disconnected)
                })
                .await
                .map_err(|_| SendError::Disconnected)?
            });
        }
        let addr = addr.to_owned();
        Box::pin(async move { self.send(&addr, data, characteristic) })
    }

    fn send_many_async(
        &self,
        addr: &str,
        data: Vec<Vec<u8>>,
        characteristic: Option<Uuid>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SendError>> + Send + '_>>
    {
        #[cfg(not(target_os = "android"))]
        if self.addressed_connect_type(addr) == Some(ConnectType::BLE) {
            return Box::pin(self.addressed_ble_send_many(addr.to_string(), data, characteristic));
        }
        if self.addressed_connect_type(addr) == Some(ConnectType::SPP) {
            let addr = addr.to_owned();
            return Box::pin(async move {
                let app = Self::app().ok_or(SendError::Disconnected)?;
                tokio::task::spawn_blocking(move || {
                    for item in data {
                        app.btclassic_spp()
                            .send(&addr, &item)
                            .map_err(|_| SendError::Disconnected)?;
                    }
                    Ok(())
                })
                .await
                .map_err(|_| SendError::Disconnected)?
            });
        }
        let addr = addr.to_owned();
        Box::pin(async move {
            for item in data {
                self.send(&addr, item, characteristic)?;
            }
            Ok(())
        })
    }

    fn subscribe(
        &self,
        addr: &str,
        cb: Arc<dyn Fn(Result<Vec<u8>, String>) + Send + Sync>,
        characteristic: Option<Uuid>,
    ) -> Result<(), SubscribeError> {
        match self
            .addressed_connect_type(addr)
            .ok_or(SubscribeError::Disconnected)?
        {
            ConnectType::SPP => {
                let app = Self::app().ok_or(SubscribeError::Disconnected)?;
                app.btclassic_spp()
                    .set_data_listener(addr, move |result| cb(result))
                    .map_err(|_| SubscribeError::Disconnected)?;
                app.btclassic_spp()
                    .start_subscription(addr)
                    .map_err(|_| SubscribeError::Disconnected)
            }
            #[cfg(not(target_os = "android"))]
            ConnectType::BLE => self.addressed_ble_subscribe(addr, cb, characteristic),
            #[cfg(target_os = "android")]
            ConnectType::BLE => {
                let app = Self::app().ok_or(SubscribeError::Disconnected)?;
                app.btclassic_spp()
                    .set_data_listener(addr, move |result| cb(result))
                    .map_err(|_| SubscribeError::Disconnected)?;
                app.btclassic_spp()
                    .start_ble_subscription(addr)
                    .map_err(|_| SubscribeError::Disconnected)
            }
        }
    }

    fn disconnect(&self, addr: &str) -> Result<(), DisconnectError> {
        let connect_type = self.addressed_connect_type(addr);
        let result = match connect_type {
            Some(ConnectType::SPP) => Self::app()
                .ok_or(DisconnectError::DeviceNotFound)?
                .btclassic_spp()
                .disconnect(addr)
                .map_err(|_| DisconnectError::DeviceNotFound),
            #[cfg(not(target_os = "android"))]
            Some(ConnectType::BLE) => self.disconnect_addressed_ble(addr),
            #[cfg(target_os = "android")]
            Some(ConnectType::BLE) => Self::app()
                .ok_or(DisconnectError::DeviceNotFound)?
                .btclassic_spp()
                .disconnect_ble(addr)
                .map_err(|_| DisconnectError::DeviceNotFound),
            None => Ok(()),
        };
        self.addressed_connect_types
            .lock()
            .unwrap()
            .remove(&Self::addressed_key(addr));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::StdImp;

    #[test]
    fn peripheral_uuids_do_not_collapse_to_the_same_mac_suffix() {
        let first = "12345678-1234-1234-1234-aabbccddeeff";
        let second = "87654321-4321-4321-4321-aabbccddeeff";
        assert_eq!(super::normalize_addr_for_dedup(first), first.to_ascii_uppercase());
        assert_ne!(super::normalize_addr_for_dedup(first), super::normalize_addr_for_dedup(second));
        assert_eq!(super::normalize_addr_for_dedup("aa-bb-cc-dd-ee-ff"), "AA:BB:CC:DD:EE:FF");
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn registering_a_ble_listener_does_not_report_a_connection() {
        let iface = StdImp::new(crate::btinterface::ConnectType::BLE);
        crate::btinterface::BluetoothInterface::set_on_connected_listener(
            &iface, "device", crate::btinterface::ConnectType::BLE,
            std::sync::Arc::new(|| panic!("listener registration is not a connection")),
        );
    }

    #[test]
    fn vivo_manufacturer_data_matches_java_scan_record_layout() {
        let data = [
            0x00, 0x03, 0x11, 0x00, 0x34, 0x12, 0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6,
        ];

        let info = StdImp::parse_vivo_manufacturer_data(&data).unwrap();

        assert_eq!(info.protocol_version, 3);
        assert_eq!(info.mask, 0x0011);
        assert_eq!(info.product_id, 0x1234);
        assert_eq!(info.mac, "A1:B2:C3:D4:E5:F6");
    }

    #[test]
    fn vivo_manufacturer_data_rejects_non_vivo_payloads() {
        assert!(StdImp::parse_vivo_manufacturer_data(&[1, 2, 3]).is_none());
        assert!(StdImp::parse_vivo_manufacturer_data(&[0; 12]).is_none());
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn classifies_ble_connect_errors_accurately() {
        use crate::btinterface::ConnectError;
        use bluest::error::{AttError, ErrorKind};
        assert_eq!(
            super::classify_ble_connect_error_parts(
                ErrorKind::ConnectionFailed,
                "connection failed:  (Peer removed pairing information)",
            ),
            ConnectError::PairingFailed
        );
        assert_eq!(
            super::classify_ble_connect_error_parts(
                ErrorKind::Timeout,
                "connection timed out: (The connection has timed out unexpectedly.)",
            ),
            ConnectError::TimedOut
        );
        assert_eq!(
            super::classify_ble_connect_error_parts(
                ErrorKind::Timeout,
                "Encryption timed out",
            ),
            ConnectError::PairingFailed
        );
        assert_eq!(
            super::classify_ble_connect_error_parts(
                ErrorKind::Protocol(AttError::INSUFFICIENT_ENCRYPTION),
                "att error",
            ),
            ConnectError::PairingFailed
        );
        assert_eq!(
            super::classify_ble_connect_error_parts(
                ErrorKind::ConnectionFailed,
                "connection limit reached",
            ),
            ConnectError::TargetRejected
        );
    }

    #[test]
    fn vivo_manufacturer_data_accepts_zero_product_id_like_official_app() {
        let data = [
            0x00, 0x03, 0x11, 0x00, 0x00, 0x00, 0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6,
        ];

        let info = StdImp::parse_vivo_manufacturer_data(&data).unwrap();

        assert_eq!(info.product_id, 0);
        assert_eq!(info.mac, "A1:B2:C3:D4:E5:F6");
    }
}
