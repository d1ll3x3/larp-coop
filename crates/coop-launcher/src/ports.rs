//! Renewable UPnP leases for an explicitly selected Internet host session.
//! Router I/O always runs outside the UI. Never use a zero (permanent) lease.
use igd_next::{
    GetGenericPortMappingEntryError::SpecifiedArrayIndexInvalid,
    PortMappingEntry as Entry, PortMappingProtocol as Protocol, SearchOptions,
    aio::{
        Gateway,
        tokio::{Tokio, search_gateway},
    },
};
use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::mpsc,
    thread,
    time::Duration,
};
use tokio::time::timeout;

const LEASE: u32 = 120;
const REFRESH: Duration = Duration::from_secs(50);
const LIMIT: Duration = Duration::from_secs(3);
type Result<T> = std::result::Result<T, &'static str>;
type Device = Gateway<Tokio>;

trait Router {
    async fn lookup(&self, port: u16, protocol: Protocol) -> Result<Option<Entry>>;
    async fn put(&self, target: SocketAddr, protocol: Protocol, tag: &str) -> Result<()>;
    async fn remove(&self, port: u16, protocol: Protocol) -> Result<()>;
}
impl Router for Device {
    async fn lookup(&self, port: u16, protocol: Protocol) -> Result<Option<Entry>> {
        // Fail closed on incomplete enumeration. Never assume a timeout means a free port.
        for i in 0..128 {
            match self.get_generic_port_mapping_entry(i).await {
                Ok(e) if e.external_port == port && e.protocol == protocol => return Ok(Some(e)),
                Ok(_) => continue,
                Err(SpecifiedArrayIndexInvalid) => return Ok(None),
                Err(_) => return Err("Router cannot verify existing rules. Use manual setup."),
            }
        }
        Err("Router has too many rules to check safely.")
    }
    async fn put(&self, target: SocketAddr, protocol: Protocol, tag: &str) -> Result<()> {
        let delete = self
            .control_schema
            .get("DeletePortMapping")
            .ok_or("Router lacks automatic cleanup.")?;
        if !["NewExternalPort", "NewProtocol"]
            .iter()
            .all(|field| delete.iter().any(|arg| arg == field))
        {
            return Err("Router lacks automatic cleanup.");
        }
        let schema = self.control_schema.get("AddPortMapping").ok_or("No port mapping support.")?;
        if ![
            "NewLeaseDuration",
            "NewPortMappingDescription",
            "NewProtocol",
            "NewInternalClient",
            "NewInternalPort",
            "NewExternalPort",
            "NewEnabled",
        ]
        .iter()
        .all(|field| schema.iter().any(|arg| arg == field))
        {
            return Err("Router lacks temporary, identifiable rules.");
        }
        self.add_port(protocol, target.port(), target, LEASE, tag)
            .await
            .map_err(|_| "Router refused a temporary rule. Check UPnP or forward manually.")
    }
    async fn remove(&self, port: u16, protocol: Protocol) -> Result<()> {
        self.remove_port(protocol, port).await.map_err(|_| "Router refused removal.")
    }
}

struct Lease {
    target: SocketAddr,
    protocol: Protocol,
    tag: String,
    attempted: bool,
}

impl Lease {
    fn owns(&self, e: &Entry) -> bool {
        e.protocol == self.protocol
            && e.remote_host.is_empty()
            && e.external_port == self.target.port()
            && e.internal_port == self.target.port()
            && e.internal_client.parse::<IpAddr>().ok() == Some(self.target.ip())
            && e.port_mapping_description == self.tag
    }
    async fn renew(&mut self, router: &impl Router) -> Result<()> {
        let port = self.target.port();
        if let Some(e) = router.lookup(port, self.protocol).await?
            && (!self.attempted || !self.owns(&e))
        {
            return Err("Port already in use. Existing router rule left unchanged.");
        }
        // A request can succeed even when its reply is lost. Re-check ownership on cleanup.
        self.attempted = true;
        router.put(self.target, self.protocol, &self.tag).await?;
        let e = router
            .lookup(port, self.protocol)
            .await?
            .ok_or("Router did not confirm the rule.")?;
        if !self.owns(&e) || !e.enabled || !(60..=LEASE).contains(&e.lease_duration) {
            return Err("Router did not confirm a short, identifiable lease. Review its settings.");
        }
        Ok(())
    }
    async fn close(&self, router: &impl Router) -> Result<()> {
        if !self.attempted {
            return Ok(());
        }
        if let Some(e) = router.lookup(self.target.port(), self.protocol).await? {
            if !self.owns(&e) {
                return Err("Router rule changed. Check it manually.");
            }
            router.remove(self.target.port(), self.protocol).await?;
            if router
                .lookup(self.target.port(), self.protocol)
                .await?
                .is_some_and(|e| self.owns(&e))
            {
                return Err("Router did not remove the lease.");
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum Event {
    Ready(Option<String>),
    Failed(&'static str),
    Closed,
}

#[derive(Default)]
pub struct Ports {
    worker: Option<Worker>,
    pub automatic: bool,
    pub saves: bool,
    pub note: Option<Event>,
}
struct Worker {
    stop: Option<mpsc::Sender<()>>,
    receive: mpsc::Receiver<Event>,
    thread: thread::JoinHandle<()>,
}
impl Ports {
    pub fn closing(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.stop.is_none())
    }
    pub fn busy(&self) -> bool {
        self.worker.is_some()
    }
    pub fn start(&mut self, port: u16) {
        if !self.automatic || self.busy() {
            return;
        }
        self.note = None;
        let (stop, rx) = mpsc::channel();
        let (tx, receive) = mpsc::channel();
        let saves = self.saves;
        let thread = thread::spawn(move || {
            let result = run(port, saves, rx, &tx);
            if let Err(e) = result {
                let _ = tx.send(Event::Failed(e));
            }
        });
        self.worker = Some(Worker {
            stop: Some(stop),
            receive,
            thread,
        });
    }
    pub fn stop(&mut self) {
        if let Some(w) = &mut self.worker
            && let Some(stop) = w.stop.take()
        {
            let _ = stop.send(());
            self.note = None;
        }
    }
    pub fn poll(&mut self, public_ip: &mut String) {
        if let Some(w) = &self.worker {
            let finished = w.thread.is_finished();
            for ev in w.receive.try_iter() {
                if let Event::Ready(ip) = &ev {
                    if w.stop.is_none() {
                        continue;
                    }
                    if let Some(ip) = ip {
                        public_ip.clone_from(ip);
                    }
                }
                self.note = Some(ev);
            }
            if finished
                && let Some(w) = self.worker.take()
                && w.thread.join().is_err()
            {
                self.note = Some(Event::Failed("Router worker stopped unexpectedly. Check the router."));
            }
        }
    }
    pub fn shutdown(&mut self) {
        self.stop();
        if let Some(w) = self.worker.take() {
            let _ = w.thread.join();
        }
    }
}
impl Drop for Ports {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(port: u16, saves: bool, stop: mpsc::Receiver<()>, events: &mpsc::Sender<Event>) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Network worker unavailable.")?;
    // Let process polling report an immediate server start failure first.
    if !matches!(
        stop.recv_timeout(Duration::from_millis(750)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        return Ok(());
    }
    let mut options = SearchOptions::default();
    options.timeout = Some(LIMIT);
    options.single_search_timeout = Some(Duration::from_secs(1));
    let router = rt
        .block_on(async { timeout(LIMIT, search_gateway(options)).await })
        .ok()
        .and_then(|r| r.ok())
        .ok_or("No UPnP router found. Check UPnP or use manual forwarding.")?;
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|_| "No local IPv4 route.")?;
    socket.connect(router.addr).map_err(|_| "No route to router.")?;
    let local = socket.local_addr().map_err(|_| "No LAN address.")?.ip();
    if !matches!(local,IpAddr::V4(ip) if ip.is_private()) || !matches!(router.addr.ip(),IpAddr::V4(ip) if ip.is_private()) {
        return Err("Automatic forwarding needs a private IPv4 LAN.");
    }
    let external = rt
        .block_on(async { timeout(Duration::from_secs(2), router.get_external_ip()).await })
        .ok()
        .and_then(|r| r.ok());
    let public = external
        .and_then(|ip| crate::net::public_v4(&ip.to_string()))
        .map(|ip| ip.to_string());
    if external.is_some() && public.is_none() {
        return Err("Router has no public IPv4. Check double NAT or CGNAT, or use Tailscale.");
    }
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|_| "Unable to generate a router rule identifier.")?;
    let tag = format!("LARP-{:016x}", u64::from_be_bytes(nonce));
    let mut leases: Vec<_> = [Protocol::UDP, Protocol::TCP]
        .into_iter()
        .take(if saves { 2 } else { 1 })
        .map(|protocol| Lease {
            target: SocketAddr::new(local, port),
            protocol,
            tag: tag.clone(),
            attempted: false,
        })
        .collect();
    maintain(&rt, &router, &mut leases, public, stop, events)
}

fn maintain(
    rt: &tokio::runtime::Runtime,
    router: &impl Router,
    leases: &mut [Lease],
    public: Option<String>,
    stop: mpsc::Receiver<()>,
    events: &mpsc::Sender<Event>,
) -> Result<()> {
    let mut first = true;
    let result = 'active: loop {
        for lease in leases.iter_mut() {
            if !matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                break 'active Ok(());
            }
            let step = rt
                .block_on(async { timeout(LIMIT, lease.renew(router)).await })
                .unwrap_or(Err("Router timed out. Check UPnP settings."));
            if step.is_err() {
                break 'active step;
            }
        }
        if first {
            let _ = events.send(Event::Ready(public.clone()));
            first = false;
        }
        if !matches!(stop.recv_timeout(REFRESH), Err(mpsc::RecvTimeoutError::Timeout)) {
            break Ok(());
        }
    };
    let mut closed = true;
    for lease in leases.iter() {
        closed &= matches!(rt.block_on(async { timeout(LIMIT, lease.close(router)).await }), Ok(Ok(())));
    }
    if !closed {
        return Err("Could not confirm removal. Check the router for a LARP rule.");
    }
    if result.is_ok() {
        let _ = events.send(Event::Closed);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use Protocol::{TCP, UDP};
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        rules: RefCell<Vec<Entry>>,
        writes: Cell<usize>,
        permanent: bool,
        deny_tcp: bool,
    }
    impl Router for Fake {
        async fn lookup(&self, port: u16, protocol: Protocol) -> Result<Option<Entry>> {
            Ok(self
                .rules
                .borrow()
                .iter()
                .find(|e| e.external_port == port && e.protocol == protocol)
                .map(|e| Entry {
                    remote_host: e.remote_host.clone(),
                    internal_client: e.internal_client.clone(),
                    port_mapping_description: e.port_mapping_description.clone(),
                    ..*e
                }))
        }
        async fn put(&self, target: SocketAddr, protocol: Protocol, tag: &str) -> Result<()> {
            if self.deny_tcp && protocol == TCP {
                return Err("denied");
            }
            self.writes.set(self.writes.get() + 1);
            self.remove(target.port(), protocol).await?;
            self.rules.borrow_mut().push(Entry {
                remote_host: String::new(),
                external_port: target.port(),
                protocol,
                internal_port: target.port(),
                internal_client: target.ip().to_string(),
                enabled: true,
                port_mapping_description: tag.into(),
                lease_duration: if self.permanent { 0 } else { LEASE },
            });
            Ok(())
        }
        async fn remove(&self, port: u16, protocol: Protocol) -> Result<()> {
            self.rules
                .borrow_mut()
                .retain(|e| e.external_port != port || e.protocol != protocol);
            Ok(())
        }
    }
    fn lease(protocol: Protocol) -> Lease {
        Lease {
            target: "192.168.1.55:27060".parse().unwrap(),
            protocol,
            tag: "LARP-test".into(),
            attempted: false,
        }
    }
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    #[test]
    fn refresh_and_close_only_our_lease() {
        runtime().block_on(async {
            let r = Fake::default();
            let mut l = lease(UDP);
            l.renew(&r).await.unwrap();
            l.renew(&r).await.unwrap();
            assert_eq!(r.writes.get(), 2);
            assert_eq!(r.rules.borrow().len(), 1);
            r.rules.borrow_mut()[0].port_mapping_description = "Other".into();
            assert!(l.renew(&r).await.is_err());
            assert!(l.close(&r).await.is_err());
            assert_eq!(r.rules.borrow().len(), 1);
            assert_eq!(r.writes.get(), 2);
            let mut next = lease(UDP);
            assert!(next.renew(&r).await.is_err());
            next.close(&r).await.unwrap();
            assert_eq!(r.rules.borrow().len(), 1);
        })
    }

    #[test]
    fn stop_and_disconnect_release_both_rules() {
        for stop_explicitly in [false, true] {
            let r = Fake::default();
            let (stop, rx) = mpsc::channel();
            let (events, msg) = mpsc::channel();
            let ui = thread::spawn(move || {
                assert!(matches!(msg.recv_timeout(Duration::from_secs(2)), Ok(Event::Ready(_))));
                if stop_explicitly {
                    stop.send(()).unwrap();
                }
                drop(stop);
                assert!(matches!(msg.recv_timeout(Duration::from_secs(2)), Ok(Event::Closed)));
            });
            maintain(&runtime(), &r, &mut [lease(UDP), lease(TCP)], None, rx, &events).unwrap();
            ui.join().unwrap();
            assert!(r.rules.borrow().is_empty());
            assert_eq!(r.writes.get(), 2);
        }
    }

    #[test]
    fn rollback_even_when_tcp_fails_or_lease_is_permanent() {
        for permanent in [true, false] {
            let r = Fake {
                permanent,
                deny_tcp: true,
                ..Default::default()
            };
            let (_stop, rx) = mpsc::channel();
            let (events, _) = mpsc::channel();
            assert!(maintain(&runtime(), &r, &mut [lease(UDP), lease(TCP)], None, rx, &events).is_err());
            assert_eq!(r.writes.get(), 1);
            assert!(r.rules.borrow().is_empty());
        }
    }

    #[test]
    fn defaults_do_not_touch_router_and_cancel_during_startup() {
        let mut p = Ports::default();
        p.start(27060);
        assert!(!p.busy());
        p.automatic = true;
        p.start(27060);
        p.shutdown();
        assert!(!p.busy());
    }
    #[test]
    fn loopback_soap_sends_temporary_lease_and_confirms_removal() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fields = |names: &str| names.split_ascii_whitespace().map(str::to_owned).collect::<Vec<_>>();
        let router=Device{
            addr,provider:Tokio,root_url:"/".into(),control_url:"/ctl".into(),control_schema_url:"/schema".into(),
            service_type:"urn:schemas-upnp-org:service:WANIPConnection:1".into(),
            control_schema:[
                ("AddPortMapping".into(),fields("NewRemoteHost NewExternalPort NewProtocol NewInternalPort NewInternalClient NewEnabled NewPortMappingDescription NewLeaseDuration")),
                ("DeletePortMapping".into(),fields("NewRemoteHost NewExternalPort NewProtocol"))
            ].into(),
        };
        let server = thread::spawn(move || {
            for step in 0..6 {
                let (mut client, _) = listener.accept().unwrap();
                client.set_read_timeout(Some(LIMIT)).unwrap();
                let mut data = Vec::new();
                while !data.ends_with(b"</s:Envelope>") {
                    let mut buf = [0; 2048];
                    let n = client.read(&mut buf).unwrap();
                    assert!(n > 0 && data.len() < 16000);
                    data.extend_from_slice(&buf[..n]);
                }
                let req = String::from_utf8(data).unwrap();
                if step == 1 || step == 4 {
                    assert!(req.contains("<NewProtocol>UDP</NewProtocol>"));
                    assert!(req.contains("<NewExternalPort>27060</NewExternalPort>"));
                } else {
                    assert!(req.contains("GetGenericPortMappingEntry"));
                }
                let xml = match step {
                    1 => {
                        assert!(req.contains("<NewLeaseDuration>120</NewLeaseDuration>"));
                        assert!(req.contains("<NewPortMappingDescription>LARP-test</NewPortMappingDescription>"));
                        "<AddPortMappingResponse/>"
                    }
                    2 | 3 => concat!(
                        "<GetGenericPortMappingEntryResponse><NewRemoteHost/><NewExternalPort>27060</NewExternalPort>",
                        "<NewProtocol>UDP</NewProtocol><NewInternalPort>27060</NewInternalPort><NewInternalClient>192.168.1.55</NewInternalClient>",
                        "<NewEnabled>1</NewEnabled><NewPortMappingDescription>LARP-test</NewPortMappingDescription>",
                        "<NewLeaseDuration>120</NewLeaseDuration></GetGenericPortMappingEntryResponse>"
                    ),
                    4 => {
                        assert!(req.contains("DeletePortMapping"));
                        "<DeletePortMappingResponse/>"
                    }
                    _ => {
                        "<Fault><detail><UPnPError><errorCode>713</errorCode><errorDescription>End</errorDescription></UPnPError></detail></Fault>"
                    }
                };
                let body = format!("<Envelope><Body>{xml}</Body></Envelope>");
                let status = if xml.contains("Fault") { "500 Error" } else { "200 OK" };
                write!(
                    client,
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        runtime().block_on(async {
            let mut l = lease(UDP);
            timeout(LIMIT, l.renew(&router)).await.unwrap().unwrap();
            timeout(LIMIT, l.close(&router)).await.unwrap().unwrap();
        });
        server.join().unwrap();
    }
}
