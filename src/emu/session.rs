//! 模拟器的 H4 控制器由本机托管，蓝牙配对记录按设备地址保存。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::codec::*;

pub type DataCallback = Arc<dyn Fn(Result<Vec<u8>, String>) + Send + Sync>;
pub type ConnectedCallback = Arc<dyn Fn() + Send + Sync>;
pub type FoundCallback = Arc<dyn Fn(String, String) + Send + Sync>;

const LOCAL_NAME: &str = "AstroBox";
/// 设备类别为智能手机，服务类别包含网络、音频和电话。
const LOCAL_COD: [u8; 3] = [0x0C, 0x02, 0x5A];
const L2CAP_MTU: u16 = 1013;
const RFCOMM_CREDITS: u8 = 7;
const IO_NO_INPUT_NO_OUTPUT: u8 = 0x03;
/// 通用绑定，认证时不要求中间人防护。
const AUTH_GENERAL_BONDING: u8 = 0x04;
const LOG_LINES: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChanState {
    WaitConnRsp,
    Config,
    Open,
    Closed,
}

#[derive(Debug)]
struct L2Chan {
    psm: u16,
    local: u16,
    remote: u16,
    initiator: bool,
    state: ChanState,
    remote_mtu: u16,
    conf_in: bool,
    conf_out: bool,
    refused: Option<u16>,
}

#[derive(Default)]
struct SdpClient {
    cid: u16,
    tid: u16,
    request: Vec<u8>,
    lists: Vec<u8>,
    result: Option<Result<Vec<u8>, String>>,
}

#[derive(Default)]
struct Rfcomm {
    cid: u16,
    mux_up: Option<bool>,
    dlci: u8,
    pn: Option<(usize, u8, bool)>,
    ua: Option<bool>,
    open: bool,
    cfc: bool,
    n1: usize,
    tx_credits: u32,
    rx_given: u32,
    closed: bool,
}

struct Link {
    addr: [u8; 6],
    handle: u16,
    connected: Option<u8>,
    disconnected: Option<u8>,
    auth: Option<u8>,
    encrypt: Option<(u8, u8)>,
    rx: Vec<u8>,
    ident: u8,
    next_cid: u16,
    chans: Vec<L2Chan>,
    sdp: SdpClient,
    rfcomm: Rfcomm,
    service: Option<[u8; 16]>,
    reconnect_only: bool,
    confirmation: Option<String>,
}

impl Link {
    fn new(addr: [u8; 6]) -> Self {
        Self {
            addr,
            handle: 0,
            connected: None,
            disconnected: None,
            auth: None,
            encrypt: None,
            rx: Vec::new(),
            ident: 0,
            next_cid: 0x0040,
            chans: Vec::new(),
            sdp: SdpClient::default(),
            rfcomm: Rfcomm::default(),
            service: None,
            reconnect_only: false,
            confirmation: None,
        }
    }

    fn up(&self) -> bool {
        self.connected == Some(0) && self.disconnected.is_none()
    }

    fn ident(&mut self) -> u8 {
        self.ident = self.ident.wrapping_add(1).max(1);
        self.ident
    }

    fn alloc_cid(&mut self) -> u16 {
        let cid = self.next_cid;
        self.next_cid += 1;
        cid
    }

    fn chan(&mut self, local: u16) -> Option<&mut L2Chan> {
        self.chans.iter_mut().find(|c| c.local == local)
    }
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    pub local_addr: String,
    pub devices: Vec<FoundDevice>,
    pub link: Option<String>,
    pub encrypted: bool,
    pub rfcomm_channel: Option<u8>,
    pub spp_open: bool,
    pub custom_rfcomm: bool,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FoundDevice {
    pub addr: String,
    pub name: String,
}

#[derive(Default)]
struct Stack {
    local: [u8; 6],
    acl_mtu: usize,
    cmd_done: Option<(u16, Vec<u8>)>,
    inquiring: bool,
    on_found: Option<FoundCallback>,
    known: Vec<([u8; 6], String)>,
    link: Option<Link>,
    link_generation: u64,
    keys: HashMap<[u8; 6], [u8; 16]>,
    key_store: Option<PathBuf>,
    data_cb: Option<DataCallback>,
    connected_cb: Option<ConnectedCallback>,
    log: Vec<String>,
    /// 日志游标包含已淘汰的行数。
    log_dropped: usize,
    tx_bytes: u64,
    rx_bytes: u64,
    /// 读线程在释放状态锁后派发本批事件。
    deliveries: Vec<Vec<u8>>,
    found: Vec<(String, String)>,
    link_lost: bool,
    out: Vec<Vec<u8>>,
}

impl Stack {
    fn confirm(&mut self, addr: [u8; 6], code: &str, accepted: bool) -> Result<(), String> {
        let link = self.link.as_mut().ok_or("没有待确认的配对请求")?;
        if !link.up() || link.addr != addr || link.confirmation.as_deref() != Some(code) {
            return Err("配对请求已失效".into());
        }
        link.confirmation = None;
        self.command(if accepted { 0x042C } else { 0x042D }, &addr);
        Ok(())
    }

    fn note(&mut self, msg: String) {
        log::info!(target: "emubt", "{msg}");
        if self.log.len() >= LOG_LINES {
            self.log.remove(0);
            self.log_dropped += 1;
        }
        self.log.push(msg);
    }

    fn command(&mut self, opcode: u16, params: &[u8]) {
        self.out.push(hci_command(opcode, params));
    }

    /// L2CAP 帧的分片长度受控制器单个 ACL 包容量约束。
    fn l2cap(&mut self, frame: Vec<u8>) {
        let Some(link) = self.link.as_ref() else { return };
        let handle = link.handle;
        let mtu = self.acl_mtu.max(27);
        for (i, chunk) in frame.chunks(mtu).enumerate() {
            self.out.push(hci_acl(handle, i == 0, chunk));
        }
    }

    fn signal(&mut self, code: u8, ident: u8, data: &[u8]) {
        self.l2cap(l2cap_signal(code, ident, data));
    }

    fn remember(&mut self, addr: [u8; 6], name: Option<String>) {
        let name = name.unwrap_or_default();
        match self.known.iter_mut().find(|(a, _)| *a == addr) {
            Some(entry) => {
                if !name.is_empty() {
                    entry.1 = name;
                }
            }
            None => self.known.push((addr, name)),
        }
    }

    fn save_keys(&self) {
        let Some(path) = self.key_store.as_ref() else { return };
        let text: String = self
            .keys
            .iter()
            .map(|(a, k)| {
                let key: String = k.iter().map(|b| format!("{b:02x}")).collect();
                format!("{}={key}\n", format_bdaddr(a))
            })
            .collect();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(err) = std::fs::write(path, text) {
            log::warn!(target: "emubt", "failed to store link keys: {err}");
        }
    }

    fn load_keys(&mut self) {
        let Some(path) = self.key_store.as_ref() else { return };
        let Ok(text) = std::fs::read_to_string(path) else { return };
        for line in text.lines() {
            let Some((addr, key)) = line.split_once('=') else { continue };
            let (Some(addr), true) = (parse_bdaddr(addr), key.len() == 32) else { continue };
            let mut k = [0u8; 16];
            if (0..16).all(|i| {
                u8::from_str_radix(&key[2 * i..2 * i + 2], 16)
                    .map(|b| k[i] = b)
                    .is_ok()
            }) {
                self.keys.insert(addr, k);
                self.remember(addr, None);
            }
        }
    }

    fn on_event(&mut self, code: u8, p: &[u8]) {
        match code {
            // 命令完成事件携带返回参数，状态事件只提供状态码。
            0x0E if p.len() >= 3 => self.cmd_done = Some((le16(p, 1), p[3..].to_vec())),
            0x0F if p.len() >= 4 => self.cmd_done = Some((le16(p, 2), vec![p[0]])),
            0x01 => self.inquiring = false,
            // 扩展查询结果可直接提供设备名，其他结果先用蓝牙地址标识。
            0x02 | 0x22 | 0x2F if p.len() >= 7 => {
                let mut addr = [0u8; 6];
                addr.copy_from_slice(&p[1..7]);
                let name = if code == 0x2F && p.len() >= 15 { eir_name(&p[15..]) } else { None };
                let shown = name.clone().unwrap_or_else(|| format_bdaddr(&addr));
                self.note(format!("inquiry: found {} ({shown})", format_bdaddr(&addr)));
                self.remember(addr, name);
                self.found.push((format_bdaddr(&addr), shown));
            }
            0x3E if p.first() == Some(&0x02) => self.on_le_adv_reports(&p[1..]),
            0x07 if p.len() >= 7 => {
                let mut addr = [0u8; 6];
                addr.copy_from_slice(&p[1..7]);
                if p[0] == 0 {
                    self.remember(addr, Some(cstr(&p[7..])));
                }
            }
            // 连接建立时按设备地址匹配，断开事件按控制器分配的句柄匹配。
            0x03 if p.len() >= 11 => {
                let status = p[0];
                let handle = le16(p, 1) & 0x0FFF;
                if let Some(link) = self.link.as_mut().filter(|l| l.addr == p[3..9]) {
                    link.connected = Some(status);
                    link.handle = handle;
                }
                self.note(format!(
                    "connection complete: status 0x{status:02x} handle 0x{handle:03x}"
                ));
            }
            0x04 if p.len() >= 6 => {
                // 模拟器桥仅允许本机发起连接。
                let mut rp = p[0..6].to_vec();
                rp.push(0x0F);
                self.command(0x040A, &rp);
                self.note(format!("refused connection from {}", format_bdaddr(&p[0..6])));
            }
            0x05 if p.len() >= 4 => {
                let reason = p[3];
                if let Some(link) = self.link.as_mut() {
                    if link.handle == le16(p, 1) & 0x0FFF {
                        link.disconnected = Some(reason);
                        link.confirmation = None;
                        let was_open = link.rfcomm.open;
                        link.rfcomm.open = false;
                        link.rfcomm.closed = true;
                        if was_open {
                            self.link_lost = true;
                        }
                    }
                }
                self.note(format!("disconnected: reason 0x{reason:02x}"));
            }
            0x06 if p.len() >= 3 => {
                if let Some(link) = self.link.as_mut() {
                    link.auth = Some(p[0]);
                }
                self.note(format!("authentication complete: status 0x{:02x}", p[0]));
            }
            0x08 if p.len() >= 4 => {
                if let Some(link) = self.link.as_mut() {
                    link.encrypt = Some((p[0], p[3]));
                }
                self.note(format!("encryption change: status 0x{:02x} mode {}", p[0], p[3]));
            }
            // 控制器按地址查询已保存的链路密钥，首次配对后上报新密钥。
            0x17 if p.len() >= 6 => {
                let mut addr = [0u8; 6];
                addr.copy_from_slice(&p[0..6]);
                match self.keys.get(&addr).copied() {
                    Some(key) => {
                        let mut rp = addr.to_vec();
                        rp.extend_from_slice(&key);
                        self.command(0x040B, &rp);
                        self.note("link key request: stored key".into());
                    }
                    None => {
                        self.command(0x040C, &addr);
                        self.note("link key request: no key, pairing".into());
                    }
                }
            }
            0x18 if p.len() >= 23 => {
                let mut addr = [0u8; 6];
                addr.copy_from_slice(&p[0..6]);
                let mut key = [0u8; 16];
                key.copy_from_slice(&p[6..22]);
                self.keys.insert(addr, key);
                self.save_keys();
                self.note(format!("bonded with {} (key type {})", format_bdaddr(&addr), p[22]));
            }
            0x31 if p.len() >= 6 => {
                let mut rp = p[0..6].to_vec();
                if self.link.as_ref().is_some_and(|l| l.service.is_some()) {
                    // 手表服务采用数字比较配对，需在两端确认六位配对码。
                    rp.extend_from_slice(&[0x01, 0x00, 0x05]);
                } else {
                    rp.extend_from_slice(&[IO_NO_INPUT_NO_OUTPUT, 0x00, AUTH_GENERAL_BONDING]);
                }
                self.command(0x042B, &rp);
            }
            0x33 if p.len() >= 10 => {
                let value = u32::from_le_bytes([p[6], p[7], p[8], p[9]]);
                match self.link.as_mut() {
                    Some(link) if link.addr == p[..6] && link.up() && !link.reconnect_only => {
                        if link.service.is_some() {
                            link.confirmation = Some(format!("{value:06}"));
                        } else {
                            self.command(0x042C, &p[..6]);
                        }
                    }
                    _ => self.command(0x042D, &p[..6]),
                }
            }
            0x34 if p.len() >= 6 => self.command(0x042F, &p[0..6]),
            0x36 if p.len() >= 7 => {
                self.note(format!("simple pairing complete: status 0x{:02x}", p[0]));
            }
            _ => {}
        }
    }

    /// 已绑定设备可通过带有公开地址的低功耗重连广播被发现。
    fn on_le_adv_reports(&mut self, p: &[u8]) {
        let Some(&count) = p.first() else { return };
        let mut i = 1;
        for _ in 0..count {
            if i + 9 > p.len() {
                return;
            }
            let (addr_type, len) = (p[i + 1], p[i + 8] as usize);
            if i + 10 + len > p.len() {
                return;
            }
            let mut addr = [0u8; 6];
            addr.copy_from_slice(&p[i + 2..i + 8]);
            let data = &p[i + 9..i + 9 + len];
            i += 10 + len;
            if addr_type != 0 || self.known.iter().any(|(a, n)| *a == addr && !n.is_empty()) {
                continue;
            }
            let name = eir_name(data);
            let shown = name.clone().unwrap_or_else(|| format_bdaddr(&addr));
            self.note(format!("LE advertising: found {} ({shown})", format_bdaddr(&addr)));
            if name.is_none() {
                // 设备名由经典蓝牙的远程名称事件补齐。
                let mut rp = addr.to_vec();
                rp.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
                self.command(0x0419, &rp);
            }
            self.remember(addr, name);
            self.found.push((format_bdaddr(&addr), shown));
        }
    }

    fn on_acl(&mut self, handle_flags: u16, data: &[u8]) {
        let Some(link) = self.link.as_mut() else { return };
        if handle_flags & 0x0FFF != link.handle {
            return;
        }
        if (handle_flags >> 12) & 0x3 == 0x1 {
            link.rx.extend_from_slice(data);
        } else {
            link.rx = data.to_vec();
        }
        if link.rx.len() < 4 || link.rx.len() < 4 + le16(&link.rx, 0) as usize {
            return;
        }
        let frame = std::mem::take(&mut link.rx);
        let len = le16(&frame, 0) as usize;
        let cid = le16(&frame, 2);
        let payload = frame[4..4 + len].to_vec();
        if cid == L2CAP_SIGNALING_CID {
            let mut at = 0;
            while at + 4 <= payload.len() {
                let n = le16(&payload, at + 2) as usize;
                if at + 4 + n > payload.len() {
                    break;
                }
                self.on_signal(payload[at], payload[at + 1], &payload[at + 4..at + 4 + n]);
                at += 4 + n;
            }
            return;
        }
        let Some(chan) = self.link.as_mut().and_then(|l| l.chan(cid)) else { return };
        match (chan.psm, chan.initiator) {
            (PSM_SDP, true) => self.on_sdp_response(&payload),
            (PSM_SDP, false) => {
                let remote = chan.remote;
                self.on_sdp_request(remote, &payload);
            }
            (PSM_RFCOMM, _) => self.on_rfcomm(&payload),
            _ => {}
        }
    }

    fn send_conf_req(&mut self, remote: u16) {
        let Some(link) = self.link.as_mut() else { return };
        let ident = link.ident();
        let mut d = remote.to_le_bytes().to_vec();
        d.extend_from_slice(&[0, 0, 0x01, 0x02]);
        d.extend_from_slice(&L2CAP_MTU.to_le_bytes());
        self.signal(SIG_CONF_REQ, ident, &d);
    }

    fn on_signal(&mut self, code: u8, ident: u8, d: &[u8]) {
        match code {
            // 设备主动请求的通道仅开放给 SDP 服务查询。
            SIG_CONN_REQ if d.len() >= 4 => {
                let (psm, scid) = (le16(d, 0), le16(d, 2));
                let Some(link) = self.link.as_mut() else { return };
                if psm == PSM_SDP {
                    let local = link.alloc_cid();
                    link.chans.push(L2Chan {
                        psm,
                        local,
                        remote: scid,
                        initiator: false,
                        state: ChanState::Config,
                        remote_mtu: 672,
                        conf_in: false,
                        conf_out: false,
                        refused: None,
                    });
                    let mut rsp = local.to_le_bytes().to_vec();
                    rsp.extend_from_slice(&scid.to_le_bytes());
                    rsp.extend_from_slice(&[0, 0, 0, 0]);
                    self.signal(SIG_CONN_RSP, ident, &rsp);
                    self.send_conf_req(scid);
                } else {
                    let mut rsp = vec![0, 0];
                    rsp.extend_from_slice(&scid.to_le_bytes());
                    rsp.extend_from_slice(&[0x02, 0x00, 0, 0]); // 不支持该服务复用号
                    self.signal(SIG_CONN_RSP, ident, &rsp);
                    self.note(format!("refused L2CAP channel for PSM 0x{psm:04x}"));
                }
            }
            SIG_CONN_RSP if d.len() >= 8 => {
                let (dcid, scid, result) = (le16(d, 0), le16(d, 2), le16(d, 4));
                let Some(chan) = self.link.as_mut().and_then(|l| l.chan(scid)) else { return };
                match result {
                    0 => {
                        chan.remote = dcid;
                        chan.state = ChanState::Config;
                        self.send_conf_req(dcid);
                    }
                    1 => {}
                    other => {
                        chan.state = ChanState::Closed;
                        chan.refused = Some(other);
                    }
                }
            }
            // 双向配置均已确认时，通道才可收发业务数据。
            SIG_CONF_REQ if d.len() >= 4 => {
                let dcid = le16(d, 0);
                let Some(chan) = self.link.as_mut().and_then(|l| l.chan(dcid)) else { return };
                chan.remote_mtu = l2cap_conf_mtu(&d[4..]).unwrap_or(672);
                chan.conf_in = true;
                if chan.conf_out {
                    chan.state = ChanState::Open;
                }
                let remote = chan.remote;
                let mut rsp = remote.to_le_bytes().to_vec();
                rsp.extend_from_slice(&[0, 0, 0, 0]);
                self.signal(SIG_CONF_RSP, ident, &rsp);
            }
            SIG_CONF_RSP if d.len() >= 6 => {
                let (scid, result) = (le16(d, 0), le16(d, 4));
                let Some(chan) = self.link.as_mut().and_then(|l| l.chan(scid)) else { return };
                if result == 0 {
                    chan.conf_out = true;
                    if chan.conf_in {
                        chan.state = ChanState::Open;
                    }
                } else {
                    chan.state = ChanState::Closed;
                    chan.refused = Some(result);
                }
            }
            // 仅关闭承载当前 RFCOMM 会话的通道时才通知上层断连。
            SIG_DISC_REQ if d.len() >= 4 => {
                let dcid = le16(d, 0);
                if let Some(link) = self.link.as_mut() {
                    if let Some(chan) = link.chan(dcid) {
                        chan.state = ChanState::Closed;
                    }
                    if link.rfcomm.cid == dcid && link.rfcomm.open {
                        link.rfcomm.open = false;
                        link.rfcomm.closed = true;
                        self.link_lost = true;
                    }
                }
                self.signal(SIG_DISC_RSP, ident, &d[0..4]);
            }
            SIG_DISC_RSP if d.len() >= 4 => {
                let scid = le16(d, 2);
                if let Some(chan) = self.link.as_mut().and_then(|l| l.chan(scid)) {
                    chan.state = ChanState::Closed;
                }
            }
            SIG_ECHO_REQ => self.signal(SIG_ECHO_RSP, ident, d),
            SIG_INFO_REQ if d.len() >= 2 => {
                let kind = le16(d, 0);
                let mut rsp = kind.to_le_bytes().to_vec();
                match kind {
                    0x0002 => rsp.extend_from_slice(&[0, 0, 0, 0, 0, 0]), // 仅支持基本模式
                    0x0003 => {
                        rsp.extend_from_slice(&[0, 0]);
                        rsp.extend_from_slice(&[0x02, 0, 0, 0, 0, 0, 0, 0]);
                    }
                    _ => rsp.extend_from_slice(&[0x01, 0x00]),
                }
                self.signal(SIG_INFO_RSP, ident, &rsp);
            }
            SIG_INFO_RSP | SIG_ECHO_RSP | SIG_COMMAND_REJECT => {}
            _ => self.signal(SIG_COMMAND_REJECT, ident, &[0, 0]),
        }
    }

    fn send_sdp(&mut self, remote: u16, pdu: u8, tid: u16, params: &[u8]) {
        let mut p = vec![pdu];
        p.extend_from_slice(&tid.to_be_bytes());
        p.extend_from_slice(&(params.len() as u16).to_be_bytes());
        p.extend_from_slice(params);
        self.l2cap(l2cap_frame(remote, &p));
    }

    /// 本机的 SDP 查询响应包含空服务列表。
    fn on_sdp_request(&mut self, remote: u16, p: &[u8]) {
        if p.len() < 5 {
            return;
        }
        let tid = be16(p, 1);
        match p[0] {
            0x02 => self.send_sdp(remote, 0x03, tid, &[0, 0, 0, 0, 0]),
            0x04 => self.send_sdp(remote, 0x01, tid, &[0x00, 0x02]),
            0x06 => self.send_sdp(remote, 0x07, tid, &[0x00, 0x02, 0x35, 0x00, 0x00]),
            _ => self.send_sdp(remote, 0x01, tid, &[0x00, 0x03]),
        }
    }

    fn on_sdp_response(&mut self, p: &[u8]) {
        let Some(link) = self.link.as_mut() else { return };
        let sdp = &mut link.sdp;
        if p.len() < 5 || be16(p, 1) != sdp.tid {
            return;
        }
        if p[0] != 0x07 || p.len() < 7 {
            sdp.result = Some(Err(format!("服务查询失败（0x{:02x}）", p[0])));
            return;
        }
        let count = be16(p, 5) as usize;
        let Some(lists) = p.get(7..7 + count) else {
            sdp.result = Some(Err("蓝牙服务信息不完整".into()));
            return;
        };
        sdp.lists.extend_from_slice(lists);
        let cont = p.get(7 + count..).unwrap_or(&[]).to_vec();
        if cont.first().copied().unwrap_or(0) == 0 {
            sdp.result = Some(Ok(std::mem::take(&mut sdp.lists)));
            return;
        }
        // 分页查询沿用上一页返回的续传标记。
        sdp.tid = sdp.tid.wrapping_add(1);
        let (cid, tid) = (sdp.cid, sdp.tid);
        let mut params = sdp.request.clone();
        params.extend_from_slice(&cont);
        let remote = link.chan(cid).map(|c| c.remote).unwrap_or(0);
        self.send_sdp(remote, 0x06, tid, &params);
    }

    fn rfcomm_send(&mut self, dlci: u8, cr: bool, control: u8, credits: Option<u8>, info: &[u8]) {
        let Some(link) = self.link.as_ref() else { return };
        let cid = link.rfcomm.cid;
        let Some(remote) = link.chans.iter().find(|c| c.local == cid).map(|c| c.remote) else {
            return;
        };
        let frame = rfcomm_frame(dlci, cr, control, credits, info);
        self.l2cap(l2cap_frame(remote, &frame));
    }

    fn on_rfcomm(&mut self, b: &[u8]) {
        let Some(link) = self.link.as_ref() else { return };
        let cfc = link.rfcomm.cfc;
        let Some(f) = rfcomm_parse(b, cfc) else { return };
        let dlci_ours = link.rfcomm.dlci;
        match (f.dlci, f.control) {
            // 通道零的确认帧决定多路复用器状态。
            (0, RF_UA) => self.link.as_mut().unwrap().rfcomm.mux_up = Some(true),
            (0, RF_DM) => self.link.as_mut().unwrap().rfcomm.mux_up = Some(false),
            (0, RF_UIH) => self.on_mux(&f.info),
            (0, RF_DISC) => {
                self.rfcomm_send(0, false, RF_UA | RF_PF, None, &[]);
                self.rfcomm_closed();
            }
            (d, RF_UA) if d == dlci_ours => self.link.as_mut().unwrap().rfcomm.ua = Some(true),
            (d, RF_DM) if d == dlci_ours => {
                let rf = &mut self.link.as_mut().unwrap().rfcomm;
                rf.ua = Some(false);
                self.rfcomm_closed();
            }
            (d, RF_DISC) => {
                self.rfcomm_send(d, false, RF_UA | RF_PF, None, &[]);
                if d == dlci_ours {
                    self.rfcomm_closed();
                }
            }
            (d, RF_SABM) => {
                // 本机不接受设备发起的数据通道。
                self.rfcomm_send(d, false, RF_DM | RF_PF, None, &[]);
            }
            // 两端独立维护发送额度，只有带负载的数据帧消耗接收额度。
            (d, RF_UIH) if d == dlci_ours => {
                let rf = &mut self.link.as_mut().unwrap().rfcomm;
                if let Some(c) = f.credits {
                    rf.tx_credits += c as u32;
                    log::debug!(target: "emubt", "band granted {c} RFCOMM credits ({} now)", rf.tx_credits);
                }
                if f.info.is_empty() {
                    return;
                }
                self.rx_bytes += f.info.len() as u64;
                self.deliveries.push(f.info);
                if rf.cfc {
                    rf.rx_given = rf.rx_given.saturating_sub(1);
                    if rf.rx_given <= 2 {
                        let grant = RFCOMM_CREDITS as u32 - rf.rx_given;
                        rf.rx_given += grant;
                        self.rfcomm_send(d, true, RF_UIH, Some(grant as u8), &[]);
                    }
                }
            }
            _ => {}
        }
    }

    fn rfcomm_closed(&mut self) {
        let Some(link) = self.link.as_mut() else { return };
        if link.rfcomm.open {
            self.link_lost = true;
        }
        link.rfcomm.open = false;
        link.rfcomm.closed = true;
    }

    fn on_mux(&mut self, m: &[u8]) {
        if m.len() < 2 {
            return;
        }
        let kind = m[0] >> 2;
        let command = m[0] & 0x02 != 0;
        let len = (m[1] >> 1) as usize;
        let v = m.get(2..2 + len).unwrap_or(&[]).to_vec();
        match (kind, command) {
            (MUX_PN, false) if v.len() >= 8 => {
                let cfc = v[1] & 0xF0 == 0xE0;
                let n1 = le16(&v, 4) as usize;
                if let Some(link) = self.link.as_mut() {
                    link.rfcomm.pn = Some((n1, v[7], cfc));
                }
            }
            (MUX_PN, true) if v.len() >= 8 => {
                let mut r = v.clone();
                if r[1] & 0xF0 == 0xF0 {
                    r[1] = (r[1] & 0x0F) | 0xE0;
                }
                r[7] = RFCOMM_CREDITS;
                self.rfcomm_send(0, true, RF_UIH, None, &rfcomm_mux(MUX_PN, false, &r));
            }
            (MUX_MSC, true) | (MUX_RLS, true) | (MUX_TEST, true) => {
                self.rfcomm_send(0, true, RF_UIH, None, &rfcomm_mux(kind, false, &v));
            }
            (MUX_RPN, true) => {
                let r = if v.len() >= 8 {
                    v
                } else {
                    // 串口参数为 115200、8N1，无流控。
                    vec![v.first().copied().unwrap_or(0), 0x07, 0x03, 0x00, 0x11, 0x13, 0x7F, 0x3F]
                };
                self.rfcomm_send(0, true, RF_UIH, None, &rfcomm_mux(MUX_RPN, false, &r));
            }
            (MUX_FCON, true) | (MUX_FCOFF, true) => {
                self.rfcomm_send(0, true, RF_UIH, None, &rfcomm_mux(kind, false, &[]));
            }
            (_, true) if kind != MUX_NSC => {
                self.rfcomm_send(0, true, RF_UIH, None, &rfcomm_mux(MUX_NSC, false, &[m[0]]));
            }
            _ => {}
        }
    }
}

/// 服务端口按控制器会话、设备地址和链路代次识别当前连接。
pub struct ServicePort {
    session: Arc<Session>,
    addr: [u8; 6],
    local: String,
    generation: u64,
    callback: Option<DataCallback>,
}

impl ServicePort {
    pub(super) fn new(session: Arc<Session>, addr: [u8; 6], uuid: [u8; 16]) -> Result<Self, String> {
        let st = session.st.lock().unwrap();
        if st.link.as_ref().and_then(|l| l.service) != Some(uuid) {
            return Err("模拟器当前连接的服务与所选服务不符".into());
        }
        let port = Self {
            session: Arc::clone(&session),
            addr,
            local: format_bdaddr(&st.local),
            generation: st.link_generation,
            callback: None,
        };
        drop(st);
        if !port.reconnectable() {
            return Err("已配对的模拟器设备服务不可用".into());
        }
        Ok(port)
    }

    pub fn local_addr(&self) -> &str {
        &self.local
    }

    // 手表主动关闭服务通道后，同一代链路仍可重连。
    fn reconnectable(&self) -> bool {
        let st = self.session.st.lock().unwrap();
        self.session.alive()
            && st.link_generation == self.generation
            && st.keys.contains_key(&self.addr)
            && st.link.as_ref().is_some_and(|link| {
                link.addr == self.addr && link.service.is_some()
            })
    }

    pub fn connected(&self) -> bool {
        let st = self.session.st.lock().unwrap();
        self.session.alive()
            && st.link_generation == self.generation
            && self.callback.as_ref().is_none_or(|cb| {
                st.data_cb.as_ref().is_some_and(|current| Arc::ptr_eq(current, cb))
            })
            && st.link.as_ref().is_some_and(|link| {
                link.addr == self.addr && link.up() && link.rfcomm.open
                    && link.service.is_some()
                    && link.encrypt.is_some_and(|(status, mode)| status == 0 && mode != 0)
            })
    }

    /// 旧链路的关闭事件归原接收端，新接收端从下一次连接起生效。
    pub fn reopen(&mut self, uuid: [u8; 16], callback: DataCallback) -> Result<(), String> {
        let _op = self.session.op_lock.lock().unwrap();
        if !self.reconnectable() {
            return Err("模拟器配对记录或服务已变更，需重新连接".into());
        }
        self.session.disconnect_link();
        self.callback = Some(callback.clone());
        self.session.set_data_callback(Some(callback));
        let result = self.session.connect_locked(self.addr, &[], false, Some(uuid), true);
        self.generation = self.session.st.lock().unwrap().link_generation;
        result
    }

    pub fn send(&self, data: &[u8]) -> Result<(), String> {
        let _op = self.session.op_lock.lock().unwrap();
        if !self.connected() {
            return Err("模拟器服务已断开".into());
        }
        self.session.send(data)
    }
}

impl Drop for ServicePort {
    fn drop(&mut self) {
        let Some(callback) = &self.callback else { return };
        let mut st = self.session.st.lock().unwrap();
        if st.link_generation == self.generation
            && st.data_cb.as_ref().is_some_and(|current| Arc::ptr_eq(current, callback))
        {
            st.data_cb = None;
        }
    }
}

pub struct Session {
    st: Mutex<Stack>,
    cv: Condvar,
    tx: Mutex<mpsc::Sender<Vec<u8>>>,
    stream: TcpStream,
    alive: AtomicBool,
    cmd_lock: Mutex<()>,
    op_lock: Mutex<()>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Session {
    pub fn open(host: &str, port: u16, key_store: Option<PathBuf>) -> Result<Arc<Self>, String> {
        let stream = TcpStream::connect((host, port))
            .map_err(|e| format!("无法连接模拟器 {host}:{port}（{e}）"))?;
        let _ = stream.set_nodelay(true);
        let reader = stream.try_clone().map_err(|e| e.to_string())?;
        let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let mut stack = Stack { key_store, acl_mtu: 1021, ..Default::default() };
        stack.load_keys();
        let session = Arc::new(Self {
            st: Mutex::new(stack),
            cv: Condvar::new(),
            tx: Mutex::new(tx),
            stream,
            alive: AtomicBool::new(true),
            cmd_lock: Mutex::new(()),
            op_lock: Mutex::new(()),
        });

        // 模拟器等待读取期间也会发送控制器事件。
        std::thread::Builder::new()
            .name("emubt-tx".into())
            .spawn(move || {
                while let Ok(pkt) = rx.recv() {
                    if writer.write_all(&pkt).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let weak = Arc::downgrade(&session);
        std::thread::Builder::new()
            .name("emubt-rx".into())
            .spawn(move || Self::reader(weak, reader))
            .map_err(|e| e.to_string())?;

        session.init()?;
        Ok(session)
    }

    fn reader(weak: std::sync::Weak<Self>, mut stream: TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let Some(s) = weak.upgrade() else { return };
            buf.extend_from_slice(&chunk[..n]);
            let mut st = s.st.lock().unwrap();
            // TCP 读取边界与 H4 帧边界独立，末尾残帧保留到下一批。
            while let Some(pkt) = take_h4(&mut buf) {
                match pkt {
                    Ok(H4Packet::Event { code, params }) => st.on_event(code, &params),
                    Ok(H4Packet::Acl { handle_flags, data }) => st.on_acl(handle_flags, &data),
                    Err(kind) => log::warn!(target: "emubt", "skipped H4 type 0x{kind:02x}"),
                }
            }
            // 本批数据和断开事件交给同一个接收端，数据先于断开事件送达。
            let out = std::mem::take(&mut st.out);
            let deliveries = std::mem::take(&mut st.deliveries);
            let found = std::mem::take(&mut st.found);
            let lost = std::mem::replace(&mut st.link_lost, false);
            let data_cb = st.data_cb.clone();
            let on_found = st.on_found.clone();
            drop(st);
            s.flush(out);
            s.cv.notify_all();
            if let Some(cb) = data_cb.as_ref() {
                for d in deliveries {
                    cb(Ok(d));
                }
                if lost {
                    cb(Err("模拟器串口通道已关闭".into()));
                }
            }
            if let Some(cb) = on_found {
                for (addr, name) in found {
                    cb(addr, name);
                }
            }
        }
        // 控制器退出时，仅向仍处于打开状态的通道报告断开。
        if let Some(s) = weak.upgrade() {
            s.alive.store(false, Ordering::SeqCst);
            let mut st = s.st.lock().unwrap();
            st.note("模拟器已断开".into());
            let open = st.link.as_ref().is_some_and(|l| l.rfcomm.open);
            st.link = None;
            let cb = st.data_cb.clone();
            drop(st);
            s.cv.notify_all();
            if let (true, Some(cb)) = (open, cb) {
                cb(Err("模拟器已断开".into()));
            }
        }
    }

    fn flush(&self, out: Vec<Vec<u8>>) {
        let tx = self.tx.lock().unwrap();
        for pkt in out {
            let _ = tx.send(pkt);
        }
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.stream.shutdown(Shutdown::Both);
        self.cv.notify_all();
    }

    /// 在同一次加锁期间收集命令，解锁后按原顺序发送。
    fn with<T>(&self, f: impl FnOnce(&mut Stack) -> T) -> T {
        let mut st = self.st.lock().unwrap();
        let r = f(&mut st);
        let out = std::mem::take(&mut st.out);
        drop(st);
        self.flush(out);
        r
    }

    fn wait<T>(
        &self,
        timeout: Duration,
        what: &str,
        mut f: impl FnMut(&mut Stack) -> Option<T>,
    ) -> Result<T, String> {
        let end = Instant::now() + timeout;
        let mut st: MutexGuard<'_, Stack> = self.st.lock().unwrap();
        loop {
            if let Some(v) = f(&mut st) {
                return Ok(v);
            }
            if !self.alive() {
                return Err("模拟器已断开".into());
            }
            let now = Instant::now();
            if now >= end {
                return Err(format!("等待{what}超时"));
            }
            st = self.cv.wait_timeout(st, end - now).unwrap().0;
        }
    }

    /// HCI 返回值的首字节为命令状态。
    fn command(&self, opcode: u16, params: &[u8]) -> Result<Vec<u8>, String> {
        let _guard = self.cmd_lock.lock().unwrap();
        self.with(|st| {
            st.cmd_done = None;
            st.command(opcode, params);
        });
        self.wait(Duration::from_secs(5), &format!("蓝牙控制器命令 0x{opcode:04x}"), |st| {
            match st.cmd_done.take() {
                Some((op, rp)) if op == opcode => Some(rp),
                other => {
                    st.cmd_done = other;
                    None
                }
            }
        })
    }

    fn command_ok(&self, opcode: u16, params: &[u8]) -> Result<Vec<u8>, String> {
        let rp = self.command(opcode, params)?;
        match rp.first() {
            Some(0) => Ok(rp),
            Some(s) => Err(format!("蓝牙控制器命令 0x{opcode:04x} 执行失败（0x{s:02x}）")),
            None => Err(format!("蓝牙控制器命令 0x{opcode:04x} 返回空响应")),
        }
    }

    fn init(&self) -> Result<(), String> {
        self.command_ok(0x0C03, &[])?; // 控制器复位
        let rp = self.command_ok(0x1009, &[])?; // 本机蓝牙地址
        let rb = self.command_ok(0x1005, &[])?; // 控制器缓冲区容量
        self.command_ok(0x0C01, &[0xFF, 0xFF, 0xFB, 0xFF, 0x07, 0xF8, 0xBF, 0x3D])?;
        self.command_ok(0x0C56, &[0x01])?; // 简易配对模式
        self.command_ok(0x0C7A, &[0x01])?; // 主机支持安全连接
        self.command_ok(0x0C45, &[0x02])?; // 扩展查询模式
        let mut name = LOCAL_NAME.as_bytes().to_vec();
        name.resize(248, 0);
        self.command_ok(0x0C13, &name)?;
        self.command_ok(0x0C24, &LOCAL_COD)?;
        // 桥接期间持续被动扫描低功耗广播。
        self.command_ok(0x0C6D, &[0x01, 0x00])?; // 主机支持低功耗蓝牙
        self.command_ok(0x200B, &[0x00, 0x60, 0x00, 0x30, 0x00, 0x00, 0x00])?;
        self.command_ok(0x200C, &[0x01, 0x00])?;
        self.with(|st| {
            if rp.len() >= 7 {
                st.local.copy_from_slice(&rp[1..7]);
            }
            if rb.len() >= 3 {
                st.acl_mtu = le16(&rb, 1) as usize;
            }
            let local = format_bdaddr(&st.local);
            st.note(format!("bridge up: local {local}, ACL {} bytes", st.acl_mtu));
        });
        Ok(())
    }

    /// 已绑定设备可按已知地址直接请求设备名。
    pub fn add_device(&self, addr: [u8; 6]) {
        self.with(|st| {
            st.note(format!("added {} by address", format_bdaddr(&addr)));
            st.remember(addr, None);
            let mut rp = addr.to_vec();
            rp.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
            st.command(0x0419, &rp);
        });
    }

    pub fn set_data_callback(&self, cb: Option<DataCallback>) {
        self.st.lock().unwrap().data_cb = cb;
    }

    pub fn set_connected_callback(&self, cb: Option<ConnectedCallback>) {
        self.st.lock().unwrap().connected_cb = cb;
    }

    pub fn knows(&self, addr: &[u8; 6]) -> bool {
        self.st.lock().unwrap().known.iter().any(|(a, _)| a == addr)
    }

    pub fn log_lines(&self, since: usize) -> (usize, Vec<String>) {
        let st = self.st.lock().unwrap();
        let skip = since.saturating_sub(st.log_dropped);
        (st.log_dropped + st.log.len(), st.log.iter().skip(skip).cloned().collect())
    }

    pub fn status(&self) -> SessionStatus {
        let st = self.st.lock().unwrap();
        let link = st.link.as_ref();
        SessionStatus {
            local_addr: format_bdaddr(&st.local),
            devices: st
                .known
                .iter()
                .map(|(a, n)| FoundDevice { addr: format_bdaddr(a), name: n.clone() })
                .collect(),
            link: link.filter(|l| l.up()).map(|l| format_bdaddr(&l.addr)),
            encrypted: link.is_some_and(|l| l.encrypt.is_some_and(|(s, m)| s == 0 && m != 0)),
            rfcomm_channel: link.filter(|l| l.rfcomm.open).map(|l| l.rfcomm.dlci >> 1),
            spp_open: link.is_some_and(|l| l.rfcomm.open),
            custom_rfcomm: link.is_some_and(|l| l.up() && l.service.is_some()),
            tx_bytes: st.tx_bytes,
            rx_bytes: st.rx_bytes,
        }
    }

    pub fn inquiry(&self, length: u8, on_found: Option<FoundCallback>) -> Result<(), String> {
        self.with(|st| {
            st.on_found = on_found;
            st.inquiring = true;
        });
        let st = self.command(0x0401, &[0x33, 0x8B, 0x9E, length, 0x00])?;
        if st.first() != Some(&0) {
            return Err(format!("蓝牙控制器拒绝搜索设备（{st:02x?}）"));
        }
        Ok(())
    }

    pub fn stop_inquiry(&self) -> Vec<FoundDevice> {
        let inquiring = self.with(|st| {
            st.on_found = None;
            std::mem::replace(&mut st.inquiring, false)
        });
        if inquiring {
            let _ = self.command(0x0402, &[]);
        }
        self.status().devices
    }

    pub fn max_send_len(&self) -> Option<usize> {
        let st = self.st.lock().unwrap();
        st.link.as_ref().filter(|l| l.rfcomm.open).map(|l| l.rfcomm.n1)
    }

    pub fn paired(&self, addr: [u8; 6]) -> bool {
        self.st.lock().unwrap().keys.contains_key(&addr)
    }

    pub fn pending_confirmation(&self) -> Option<(String, String)> {
        let st = self.st.lock().unwrap();
        let link = st.link.as_ref()?;
        Some((format_bdaddr(&link.addr), link.confirmation.clone()?))
    }

    pub fn confirm(&self, addr: [u8; 6], code: &str, accepted: bool) -> Result<(), String> {
        self.with(|st| st.confirm(addr, code, accepted))
    }

    pub fn cancel_pending(&self) {
        self.with(|st| {
            if let Some(link) = st.link.as_mut() {
                let addr = link.addr;
                if link.confirmation.take().is_some() {
                    st.command(0x042D, &addr);
                }
            }
        });
        self.close();
    }

    pub fn connect(&self, addr: [u8; 6], fallback: &[u8], unpair: bool) -> Result<(), String> {
        self.connect_target(addr, fallback, unpair, None, false)
    }

    pub fn connect_target(&self, addr: [u8; 6], fallback: &[u8], unpair: bool,
        service: Option<[u8; 16]>, reconnect_only: bool) -> Result<(), String> {
        let _op = self.op_lock.lock().unwrap();
        self.connect_locked(addr, fallback, unpair, service, reconnect_only)
    }

    fn connect_locked(&self, addr: [u8; 6], fallback: &[u8], unpair: bool,
        service: Option<[u8; 16]>, reconnect_only: bool) -> Result<(), String> {
        if reconnect_only && !self.paired(addr) {
            return Err("找不到此设备的配对记录".into());
        }
        if self.st.lock().unwrap().link.as_ref().is_some_and(|l| l.up()) {
            self.disconnect_link();
        }
        self.with(|st| {
            if unpair && st.keys.remove(&addr).is_some() {
                st.save_keys();
            }
            let mut link = Link::new(addr);
            link.service = service;
            link.reconnect_only = reconnect_only;
            st.link_generation = st.link_generation.wrapping_add(1);
            st.link = Some(link);
            st.note(format!("connecting to {}", format_bdaddr(&addr)));
        });
        let mut params = addr.to_vec();
        params.extend_from_slice(&[0x18, 0xCC, 0x01, 0x00, 0x00, 0x00, 0x01]);
        self.command_ok(0x0405, &params)?;
        let status = self.wait(Duration::from_secs(15), "设备连接", |st| {
            st.link.as_ref()?.connected
        })?;
        if status != 0 {
            self.with(|st| st.link = None);
            return Err(format!("设备未响应连接请求（0x{status:02x}）"));
        }

        let result = self.secure_and_open(fallback, service, reconnect_only);
        if result.is_err() {
            self.disconnect_link();
        } else {
            let cb = self.st.lock().unwrap().connected_cb.clone();
            if let Some(cb) = cb {
                cb();
            }
        }
        result
    }

    fn handle(&self) -> Result<u16, String> {
        let st = self.st.lock().unwrap();
        st.link.as_ref().filter(|l| l.up()).map(|l| l.handle).ok_or_else(|| "蓝牙连接已断开".into())
    }

    fn secure_and_open(&self, fallback: &[u8], service: Option<[u8; 16]>, reconnect_only: bool) -> Result<(), String> {
        // 首次认证返回密钥缺失时允许重新配对一次，重连模式保留现有密钥。
        for attempt in 0..2 {
            let h = self.handle()?;
            self.with(|st| st.link.as_mut().map(|l| l.auth = None));
            self.command_ok(0x0411, &h.to_le_bytes())?;
            let status = self.wait(Duration::from_secs(60), "蓝牙配对", |st| {
                let l = st.link.as_ref()?;
                l.auth.or_else(|| l.disconnected.map(|_| 0xFF))
            })?;
            match status {
                0 => break,
                0x06 if attempt == 0 && !reconnect_only => {
                    self.with(|st| {
                        let addr = st.link.as_ref().map(|l| l.addr);
                        if let Some(a) = addr {
                            st.keys.remove(&a);
                            st.save_keys();
                        }
                    });
                }
                0x05 => {
                    return Err("设备拒绝配对。重新连接时需在设备上确认配对。"
                        .into())
                }
                s => return Err(format!("蓝牙认证失败（0x{s:02x}）")),
            }
        }
        let h = self.handle()?;
        // 控制器须同时报告成功状态和有效加密模式。
        self.command_ok(0x0413, &[h as u8, (h >> 8) as u8, 0x01])?;
        let (st, mode) = self.wait(Duration::from_secs(10), "蓝牙加密", |st| {
            st.link.as_ref()?.encrypt
        })?;
        if st != 0 || mode == 0 {
            return Err(format!("无法启用蓝牙加密（0x{st:02x}）"));
        }

        // 指定服务 UUID 时，通道范围由该服务的 SDP 记录确定。
        let discovered = if service.is_some() {
            self.sdp_channels(service)?
        } else { self.sdp_channels(None).unwrap_or_else(|err| {
            self.with(|st| st.note(format!("SDP: {err}; using fallback channels")));
            Vec::new()
        }) };
        let channels = if service.is_some() {
            if discovered.is_empty() { return Err("设备的 RFCOMM 服务不可用".into()); }
            discovered
        } else {
            prioritize_spp_channels(&discovered, fallback)
        };
        self.with(|st| st.note(format!("SPP channel order: {channels:?}")));
        // 同一复用会话按优先级尝试各候选通道。
        self.rfcomm_open_mux()?;
        for ch in channels {
            match self.rfcomm_open_dlc(ch) {
                Ok(()) => return Ok(()),
                Err(err) => self.with(|st| st.note(format!("RFCOMM channel {ch}: {err}"))),
            }
        }
        Err("设备未接受串口连接".into())
    }

    fn l2cap_open(&self, psm: u16) -> Result<u16, String> {
        let local = self.with(|st| {
            let link = st.link.as_mut()?;
            let local = link.alloc_cid();
            link.chans.push(L2Chan {
                psm,
                local,
                remote: 0,
                initiator: true,
                state: ChanState::WaitConnRsp,
                remote_mtu: 672,
                conf_in: false,
                conf_out: false,
                refused: None,
            });
            let ident = link.ident();
            let mut d = psm.to_le_bytes().to_vec();
            d.extend_from_slice(&local.to_le_bytes());
            st.signal(SIG_CONN_REQ, ident, &d);
            Some(local)
        });
        let local = local.ok_or("蓝牙连接已断开")?;
        let state = self.wait(Duration::from_secs(10), "蓝牙数据通道", |st| {
            let link = st.link.as_mut()?;
            if !link.up() {
                return Some(Err("蓝牙连接已断开".to_string()));
            }
            let chan = link.chan(local)?;
            match chan.state {
                ChanState::Open => Some(Ok(())),
                ChanState::Closed => Some(Err(format!(
                    "设备拒绝连接服务 0x{psm:04x}（0x{:04x}）",
                    chan.refused.unwrap_or(0)
                ))),
                _ => None,
            }
        })?;
        state.map(|_| local)
    }

    fn l2cap_close(&self, local: u16) {
        self.with(|st| {
            let Some(link) = st.link.as_mut() else { return };
            let Some(remote) = link.chan(local).map(|c| c.remote) else { return };
            let ident = link.ident();
            let mut d = remote.to_le_bytes().to_vec();
            d.extend_from_slice(&local.to_le_bytes());
            st.signal(SIG_DISC_REQ, ident, &d);
        });
    }

    fn sdp_channels(&self, service: Option<[u8; 16]>) -> Result<Vec<u8>, String> {
        let cid = self.l2cap_open(PSM_SDP)?;
        let mut req = if let Some(uuid) = service {
            let mut el = vec![0x1c];
            el.extend_from_slice(&uuid);
            sdp_seq(&el)
        } else {
            sdp_seq(&[0x19, 0x11, 0x01])
        };
        req.extend_from_slice(&[0xFF, 0xFF]);
        req.extend_from_slice(&sdp_seq(&[0x0A, 0x00, 0x00, 0xFF, 0xFF]));
        self.with(|st| {
            let Some(link) = st.link.as_mut() else { return };
            link.sdp = SdpClient { cid, tid: 1, request: req.clone(), ..Default::default() };
            let remote = link.chan(cid).map(|c| c.remote).unwrap_or(0);
            let mut params = req.clone();
            params.push(0x00);
            st.send_sdp(remote, 0x06, 1, &params);
        });
        let lists = self.wait(Duration::from_secs(10), "蓝牙服务查询响应", |st| {
            st.link.as_mut()?.sdp.result.take()
        });
        self.l2cap_close(cid);
        let lists = lists??;
        let (el, _) = sdp_parse(&lists).ok_or("蓝牙服务信息格式无效")?;
        let mut channels = sdp_rfcomm_channels(&el);
        channels.retain(|ch| (1..=30).contains(ch));
        self.with(|st| st.note(format!("SDP: SPP on RFCOMM channel(s) {channels:?}")));
        Ok(channels)
    }

    fn rfcomm_open_mux(&self) -> Result<(), String> {
        let cid = self.l2cap_open(PSM_RFCOMM)?;
        let mtu = self.with(|st| {
            let link = st.link.as_mut()?;
            let remote_mtu = link.chan(cid)?.remote_mtu;
            link.rfcomm = Rfcomm { cid, ..Default::default() };
            st.rfcomm_send(0, true, RF_SABM | RF_PF, None, &[]);
            Some(remote_mtu.min(L2CAP_MTU) as usize)
        });
        let mtu = mtu.ok_or("蓝牙连接已断开")?;
        let up = self.wait(Duration::from_secs(10), "串口复用会话", |st| {
            st.link.as_ref()?.rfcomm.mux_up
        })?;
        if !up {
            return Err("设备拒绝建立串口复用会话".into());
        }
        self.with(|st| {
            if let Some(link) = st.link.as_mut() {
                link.rfcomm.n1 = mtu - 6;
            }
        });
        Ok(())
    }

    fn rfcomm_open_dlc(&self, channel: u8) -> Result<(), String> {
        let dlci = channel << 1;
        self.with(|st| {
            let Some(link) = st.link.as_mut() else { return };
            let n1 = link.rfcomm.n1 as u16;
            link.rfcomm.dlci = dlci;
            link.rfcomm.pn = None;
            link.rfcomm.ua = None;
            link.rfcomm.closed = false;
            let mut pn = vec![dlci, 0xF0, 0x07, 0x00];
            pn.extend_from_slice(&n1.to_le_bytes());
            pn.extend_from_slice(&[0x00, RFCOMM_CREDITS]);
            st.rfcomm_send(0, true, RF_UIH, None, &rfcomm_mux(MUX_PN, true, &pn));
        });
        let (n1, credits, cfc) = self.wait(Duration::from_secs(10), "串口参数", |st| {
            st.link.as_ref()?.rfcomm.pn
        })?;
        self.with(|st| {
            let Some(link) = st.link.as_mut() else { return };
            let rf = &mut link.rfcomm;
            rf.n1 = n1.min(rf.n1).max(1);
            rf.cfc = cfc;
            rf.tx_credits = if cfc { credits as u32 } else { u32::MAX };
            rf.rx_given = RFCOMM_CREDITS as u32;
            st.rfcomm_send(dlci, true, RF_SABM | RF_PF, None, &[]);
        });
        let ua = self.wait(Duration::from_secs(10), "串口通道", |st| {
            st.link.as_ref()?.rfcomm.ua
        })?;
        if !ua {
            return Err("设备拒绝连接".into());
        }
        self.with(|st| {
            let msc = [(dlci << 2) | 0x03, 0x8D];
            st.rfcomm_send(0, true, RF_UIH, None, &rfcomm_mux(MUX_MSC, true, &msc));
            if let Some(link) = st.link.as_mut() {
                link.rfcomm.open = true;
                link.rfcomm.closed = false;
            }
            st.note(format!("SPP open on RFCOMM channel {channel} (frame {n1})"));
        });
        Ok(())
    }

    pub fn send(&self, data: &[u8]) -> Result<(), String> {
        let n1 = self.max_send_len().ok_or("设备未连接")?;
        for chunk in data.chunks(n1.max(1)) {
            let waited = Instant::now();
            self.wait(Duration::from_secs(10), "串口发送额度", |st| {
                let rf = &mut st.link.as_mut()?.rfcomm;
                if !rf.open {
                    return Some(Err("串口通道已关闭".to_string()));
                }
                if rf.tx_credits == 0 {
                    return None;
                }
                if rf.cfc {
                    rf.tx_credits -= 1;
                }
                Some(Ok(()))
            })??;
            let waited = waited.elapsed();
            if waited > Duration::from_millis(5) {
                log::debug!(target: "emubt", "waited {} ms for RFCOMM credits", waited.as_millis());
            }
            self.with(|st| {
                let dlci = st.link.as_ref().map(|l| l.rfcomm.dlci).unwrap_or(0);
                st.tx_bytes += chunk.len() as u64;
                st.rfcomm_send(dlci, true, RF_UIH, None, chunk);
            });
        }
        Ok(())
    }

    fn disconnect_link(&self) {
        let handle = {
            let st = self.st.lock().unwrap();
            st.link.as_ref().filter(|l| l.up()).map(|l| l.handle)
        };
        if let Some(h) = handle {
            let _ = self.command(0x0406, &[h as u8, (h >> 8) as u8, 0x13]);
            let _ = self.wait(Duration::from_secs(3), "设备断开", |st| {
                st.link.as_ref().map_or(Some(()), |l| l.disconnected.map(|_| ()))
            });
        }
        self.with(|st| st.link = None);
    }

    pub fn disconnect(&self) {
        let _op = self.op_lock.lock().unwrap();
        self.disconnect_link();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod service_tests {
    use super::*;
    #[test]
    fn numeric_confirmation_requires_matching_pending_link() {
        let addr = [5; 6];
        let mut link = Link::new(addr);
        link.connected = Some(0);
        link.service = Some([4;16]);
        let mut st = Stack { link: Some(link), ..Default::default() };
        let mut event = addr.to_vec();
        event.extend_from_slice(&73u32.to_le_bytes());
        st.on_event(0x33, &event);
        assert!(st.out.is_empty());
        assert!(st.confirm([6;6], "000073", true).is_err());
        assert!(st.confirm(addr, "000074", true).is_err());
        st.confirm(addr, "000073", true).unwrap();
        assert!(st.confirm(addr, "000073", true).is_err());
        assert_eq!(st.out.len(),1);
    }
}
