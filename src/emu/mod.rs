//! 模拟器通过 TCP 提供虚拟蓝牙控制器。设备路由按蓝牙地址选择对应的控制器。

mod codec;
mod session;

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use serde::Serialize;
use tauri::ipc::Channel;

pub use session::{FoundDevice, ServicePort, SessionStatus};
use session::Session;

use crate::btinterface::{
    BluetoothDevice, ConnectError, ConnectType, DisconnectError, ScanError, SendError,
    SubscribeError,
};

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStatus {
    pub attached: bool,
    pub endpoint: Option<String>,
    #[serde(flatten)]
    pub session: SessionStatus,
}

#[derive(Default)]
struct Bridge {
    session: Option<Arc<Session>>,
    endpoint: Option<String>,
}

pub struct EmuBridge {
    inner: Mutex<Bridge>,
}

impl std::fmt::Debug for EmuBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmuBridge").finish_non_exhaustive()
    }
}

/// 一个进程同时接入一个模拟器控制器。
pub fn bridge() -> &'static EmuBridge {
    static BRIDGE: OnceLock<EmuBridge> = OnceLock::new();
    BRIDGE.get_or_init(|| EmuBridge { inner: Mutex::new(Bridge::default()) })
}

impl EmuBridge {
    fn session(&self) -> Option<Arc<Session>> {
        let mut inner = self.inner.lock().unwrap();
        if inner.session.as_ref().is_some_and(|s| !s.alive()) {
            inner.session = None;
        }
        inner.session.clone()
    }

    /// 重连时从 `key_store` 读取该控制器的蓝牙配对记录。
    pub fn attach(&self, host: &str, port: u16, key_store: Option<PathBuf>) -> Result<BridgeStatus, String> {
        self.detach();
        let session = Session::open(host, port, key_store)?;
        {
            let mut inner = self.inner.lock().unwrap();
            inner.session = Some(session.clone());
            inner.endpoint = Some(format!("{host}:{port}"));
        }
        session.inquiry(2, None)?;
        Ok(self.status())
    }

    pub fn detach(&self) {
        let session = {
            let mut inner = self.inner.lock().unwrap();
            inner.endpoint = None;
            inner.session.take()
        };
        if let Some(s) = session {
            s.disconnect();
            s.close();
        }
    }

    pub fn status(&self) -> BridgeStatus {
        let session = self.session();
        BridgeStatus {
            attached: session.is_some(),
            endpoint: self.inner.lock().unwrap().endpoint.clone(),
            session: session.map(|s| s.status()).unwrap_or_default(),
        }
    }

    pub fn rescan(&self) -> Result<(), String> {
        let session = self.session().ok_or("尚未接入模拟器")?;
        session.inquiry(4, None)
    }

    pub fn add_device(&self, addr: &str) -> Result<(), String> {
        let session = self.session().ok_or("尚未接入模拟器")?;
        let a = codec::parse_bdaddr(&crate::stdimp::normalize_addr_for_dedup(addr))
            .ok_or_else(|| format!("蓝牙地址格式无效（{addr}）"))?;
        session.add_device(a);
        Ok(())
    }

    /// 返回从 `since` 开始的日志和下次读取的起始位置。
    pub fn log(&self, since: usize) -> (usize, Vec<String>) {
        self.session().map(|s| s.log_lines(since)).unwrap_or((0, Vec::new()))
    }

    pub fn owns(&self, addr: &str) -> bool {
        match (self.session(), codec::parse_bdaddr(&crate::stdimp::normalize_addr_for_dedup(addr))) {
            (Some(s), Some(a)) => s.knows(&a),
            _ => false,
        }
    }

    pub fn attached(&self) -> bool {
        self.session().is_some()
    }

    pub fn start_scan(&self, channel: Channel<BluetoothDevice>) -> Result<(), ScanError> {
        let session = self.session().ok_or(ScanError::AdapterNotFound)?;
        let on_found = Arc::new(move |addr: String, name: String| {
            let _ = channel.send(BluetoothDevice { name, addr, connect_type: Some(ConnectType::SPP) });
        });
        session.inquiry(8, Some(on_found)).map_err(|err| {
            log::warn!(target: "emubt", "inquiry failed: {err}");
            ScanError::AdapterNotFound
        })
    }

    pub fn stop_scan(&self) -> Vec<BluetoothDevice> {
        let Some(session) = self.session() else { return Vec::new() };
        session
            .stop_inquiry()
            .into_iter()
            .map(|d| BluetoothDevice { name: d.name, addr: d.addr, connect_type: Some(ConnectType::SPP) })
            .collect()
    }

    pub fn connect(&self, addr: &str, fallback: &[u8], unpair: bool) -> Result<(), ConnectError> {
        let session = self.session().ok_or(ConnectError::DeviceNotFound)?;
        let a = codec::parse_bdaddr(&crate::stdimp::normalize_addr_for_dedup(addr))
            .ok_or(ConnectError::DeviceNotFound)?;
        session.connect(a, fallback, unpair).map_err(|err| {
            log::warn!(target: "emubt", "connect {addr} failed: {err}");
            ConnectError::TargetRejected
        })
    }

    fn service_target(&self, addr: &str) -> Result<(Arc<Session>, [u8; 6]), String> {
        let session = self.session().ok_or("模拟器已断开")?;
        let addr = codec::parse_bdaddr(&crate::stdimp::normalize_addr_for_dedup(addr))
            .ok_or("蓝牙地址格式无效")?;
        Ok((session, addr))
    }

    pub fn paired(&self, addr: &str) -> bool {
        self.service_target(addr).is_ok_and(|(session, addr)| session.paired(addr))
    }

    /// 手表服务端口仅在创建时绑定的本地控制器会话中有效。
    pub fn local_service(&self, addr: &str, uuid: [u8; 16]) -> Result<ServicePort, String> {
        let addr = codec::parse_bdaddr(addr).ok_or("蓝牙地址格式无效")?;
        let session = {
            let inner = self.inner.lock().unwrap();
            if !inner.endpoint.as_deref().is_some_and(|ep| ep.starts_with("127.0.0.1:")) {
                return Err("管理手表需连接本机模拟器".into());
            }
            inner.session.clone().ok_or("模拟器已断开")?
        };
        ServicePort::new(session, addr, uuid)
    }

    pub fn connect_service(&self, addr: &str, uuid: [u8; 16]) -> Result<(), String> {
        let (session, addr) = self.service_target(addr)?;
        session.connect_target(addr, &[], false, Some(uuid), false)
    }

    pub fn reconnect_service(&self, addr: &str, uuid: [u8; 16]) -> Result<(), String> {
        let (session, addr) = self.service_target(addr)?;
        session.connect_target(addr, &[], false, Some(uuid), true)
    }

    pub fn pending_confirmation(&self) -> Option<(String, String)> {
        self.session()?.pending_confirmation()
    }

    pub fn confirm(&self, addr: &str, code: &str, accepted: bool) -> Result<(), String> {
        let (session, addr) = self.service_target(addr)?;
        session.confirm(addr, code, accepted)
    }

    pub fn cancel_pending(&self) {
        if let Some(session) = self.session() {
            session.cancel_pending();
        }
    }

    pub fn set_on_connected(&self, cb: Arc<dyn Fn() + Send + Sync + 'static>) {
        if let Some(s) = self.session() {
            s.set_connected_callback(Some(cb));
        }
    }

    pub fn max_send_len(&self) -> Option<usize> {
        self.session()?.max_send_len()
    }

    pub fn send(&self, data: &[u8]) -> Result<(), SendError> {
        let session = self.session().ok_or(SendError::Disconnected)?;
        session.send(data).map_err(|err| {
            log::warn!(target: "emubt", "send failed: {err}");
            SendError::Disconnected
        })
    }

    pub fn send_async(&self, data: Vec<Vec<u8>>) -> Pin<Box<dyn Future<Output = Result<(), SendError>> + Send + 'static>> {
        let session = self.session();
        Box::pin(async move {
            let session = session.ok_or(SendError::Disconnected)?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let r = data.iter().try_for_each(|d| session.send(d));
                let _ = tx.send(r);
            });
            match rx.await {
                Ok(Ok(())) => Ok(()),
                _ => Err(SendError::Disconnected),
            }
        })
    }

    pub fn subscribe(&self, cb: Arc<dyn Fn(Result<Vec<u8>, String>) + Send + Sync>) -> Result<(), SubscribeError> {
        let session = self.session().ok_or(SubscribeError::Disconnected)?;
        session.set_data_callback(Some(cb));
        Ok(())
    }

    pub fn disconnect(&self) -> Result<(), DisconnectError> {
        let session = self.session().ok_or(DisconnectError::DeviceNotFound)?;
        session.disconnect();
        session.set_data_callback(None);
        Ok(())
    }
}
