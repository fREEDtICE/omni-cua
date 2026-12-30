//! A single admission record per device. A waiting generation retains its
//! position across retries. Only an explicit release transfers a goal lease.
use axum::http::HeaderMap;
use omni_cua_runtime::session_brain::HostedInput;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

type Shared = Arc<Mutex<Device>>;
type Ticket = (String, String, String);
#[derive(Default)]
pub(super) struct Devices(Mutex<HashMap<String, Shared>>);
#[derive(Default)]
struct Device {
    owner: Option<(String, String)>,
    queue: VecDeque<Ticket>,
    active: Option<(String, watch::Sender<bool>)>,
    busy: usize,
    direct: Option<Arc<HostedInput>>,
    releasing: HashMap<String, (usize, bool)>,
    closed: HashSet<String>,
    retired: HashSet<(String, String)>,
    released: HashSet<(String, String)>,
    submitted: HashSet<String>,
}
#[derive(Default)]
pub(super) struct Fence {
    pub direct: Arc<HostedInput>,
    id: String,
    device: Shared,
}
pub(super) struct Permit {
    device: Shared,
    pub command: Option<(String, String, watch::Receiver<bool>)>,
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut d) = self.device.lock() {
            d.busy -= 1;
        }
    }
}
// A stop of one hosted session fences all aliases of the same device.
// A dropped attempt or any overlapping failure requires a fresh retry.
pub(super) struct Release {
    device: Shared,
    id: String,
    pub confirmed: bool,
}

impl Drop for Release {
    fn drop(&mut self) {
        if let Ok(mut d) = self.device.lock()
            && let Some((pending, failed)) = d.releasing.get_mut(&self.id)
        {
            *pending -= 1;
            *failed |= !self.confirmed;
            if *pending == 0 && !*failed {
                d.releasing.remove(&self.id);
            }
        }
    }
}

impl Devices {
    pub fn attach(&self, device: &str, session: &str) -> Fence {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        Fence {
            direct: Default::default(),
            id: session.into(),
            device: all.entry(device.to_owned()).or_default().clone(),
        }
    }
}
pub(super) enum Stop {
    Legacy(Release),
    Generation(String),
    Retired,
}
fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut fields = headers.get_all(name).iter();
    let value = fields
        .next()
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| ())?;
    if fields.next().is_some() {
        return Err(());
    }
    Ok(value)
}

pub(super) fn sequence(headers: &HeaderMap, key: &str) -> Result<Option<u64>, ()> {
    let Some(raw) = single(headers, key)? else {
        return Ok(None);
    };
    let id = raw.parse::<u64>().map_err(|_| ())?;
    if id == 0
        || headers.contains_key("omni-generation")
        || headers.contains_key("omni-operation")
        || (headers.contains_key("omni-direct-retire") && headers.contains_key("omni-direct-input"))
    {
        return Err(());
    }
    Ok(Some(id))
}

fn field<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let Some(value) = single(headers, name)? else {
        return Ok(None);
    };
    if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(());
    }
    Ok(Some(value))
}

impl Fence {
    fn releasing(&self, d: &mut Device) -> Release {
        let (pending, failed) = d.releasing.entry(self.id.clone()).or_default();
        if *pending == 0 {
            *failed = false;
        }
        *pending += 1;
        Release {
            device: self.device.clone(),
            id: self.id.clone(),
            confirmed: false,
        }
    }
    fn peer_active(&self, d: &Device) -> bool {
        d.direct.as_ref().is_some_and(|peer| {
            !Arc::ptr_eq(peer, &self.direct) && (d.busy != 0 || peer.holds_input())
        })
    }
    fn owns(&self, d: &Device) -> bool {
        d.owner.as_ref().is_some_and(|(s, _)| s == &self.id)
    }
    pub fn reserve(&self, h: &HeaderMap) -> Result<bool, ()> {
        let goal = field(h, "omni-goal")?.ok_or(())?;
        let g = field(h, "omni-generation")?.ok_or(())?;
        let key = (self.id.clone(), goal.to_owned());
        let mut d = self.device.lock().map_err(|_| ())?;
        if d.closed.contains(&self.id)
            || d.retired.contains(&(self.id.clone(), g.into()))
            || d.released.contains(&key)
        {
            return Err(());
        }
        if !d.releasing.is_empty() || d.direct.as_ref().is_some_and(|active| active.holds_input()) {
            return Ok(false);
        }
        if self.owns(&d) {
            if d.owner.as_ref() != Some(&key) {
                return Err(());
            }
            if let Some((current, tx)) = &d.active {
                return Ok(current == g && !*tx.borrow());
            }
            if d.busy != 0 {
                return Ok(false);
            }
        } else {
            let ticket = (self.id.clone(), goal.to_owned(), g.to_owned());
            if !d.queue.contains(&ticket) {
                d.queue.push_back(ticket.clone());
            }
            if d.queue.front() != Some(&ticket) || d.busy != 0 || d.owner.is_some() {
                return Ok(false);
            }
            d.queue.pop_front();
            d.owner = Some(key);
        }
        d.active = Some((g.into(), watch::channel(false).0));
        Ok(true)
    }
    pub fn release(&self, h: &HeaderMap) -> Result<(), ()> {
        let goal = field(h, "omni-goal")?.ok_or(())?;
        let key = (self.id.clone(), goal.to_owned());
        let mut d = self.device.lock().map_err(|_| ())?;
        if d.owner.as_ref() == Some(&key) {
            if d.active.is_some() {
                return Err(());
            }
            d.owner = None;
        }
        d.queue.retain(|(s, k, _)| s != &self.id || k != goal);
        d.released.insert(key);
        Ok(())
    }
    pub fn register(&self, h: &HeaderMap) -> Result<Permit, ()> {
        let mut d = self.device.lock().map_err(|_| ())?;
        if d.closed.contains(&self.id) || !d.releasing.is_empty() {
            return Err(());
        }
        let command = match (field(h, "omni-generation")?, field(h, "omni-operation")?) {
            (None, None)
                if d.owner.is_none()
                    && d.queue.is_empty()
                    && d.busy == 0
                    && !self.peer_active(&d) =>
            {
                d.direct = Some(self.direct.clone());
                None
            }
            (Some(g), Some(op)) if d.busy == 0 && self.owns(&d) => {
                let (active, tx) = d.active.as_ref().ok_or(())?;
                if active != g || *tx.borrow() {
                    return Err(());
                }
                let cancel = tx.subscribe();
                if !d.submitted.insert(op.into()) {
                    return Err(());
                }
                Some((g.into(), op.into(), cancel))
            }
            _ => return Err(()),
        };
        d.busy += 1;
        Ok(Permit {
            device: self.device.clone(),
            command,
        })
    }
    pub fn revoke(&self, h: &HeaderMap) -> Result<Stop, ()> {
        let g = field(h, "omni-generation")?;
        let mut d = self.device.lock().map_err(|_| ())?;
        if let Some(g) = g {
            d.queue.retain(|(s, _, id)| s != &self.id || id != g);
            d.retired.insert((self.id.clone(), g.into()));
        }
        // A direct retirement cannot revoke a newer managed generation.
        if h.contains_key("omni-direct-retire") && d.owner.is_some() {
            return Err(());
        }
        if self.owns(&d)
            && let Some((active, tx)) = &d.active
        {
            if g.is_some_and(|g| g != active) {
                return Ok(Stop::Retired);
            }
            tx.send_replace(true);
            return Ok(Stop::Generation(active.clone()));
        }
        if g.is_some() {
            return Ok(Stop::Retired);
        }
        if d.owner.is_some() || self.peer_active(&d) {
            return Err(());
        }
        if d.closed.contains(&self.id) {
            return Err(());
        }
        Ok(Stop::Legacy(self.releasing(&mut d)))
    }
    pub fn stopped(&self, g: &str) -> Result<(), ()> {
        let mut d = self.device.lock().map_err(|_| ())?;
        if self.owns(&d)
            && d.active
                .as_ref()
                .is_some_and(|(id, tx)| g == id && *tx.borrow())
        {
            d.retired.insert((self.id.clone(), g.into()));
            d.active = None;
        }
        Ok(())
    }
    pub fn close(&self) -> (Option<String>, Option<Release>) {
        let mut d = self.device.lock().unwrap_or_else(|e| e.into_inner());
        d.closed.insert(self.id.clone());
        d.queue.retain(|(s, _, _)| s != &self.id);
        if d.owner.is_none() && !self.peer_active(&d) {
            return (None, Some(self.releasing(&mut d)));
        }
        if self.owns(&d)
            && let Some((g, tx)) = &d.active
        {
            tx.send_replace(true);
            return (Some(g.clone()), None);
        }
        (None, None)
    }
    pub fn detached(&self) {
        if let Ok(mut d) = self.device.lock() {
            // Permanent retirement covers any earlier overlapping failure.
            d.releasing.remove(&self.id);
            if self.owns(&d) {
                d.owner = None;
                d.active = None;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        for (key, s) in [
            ("omni-goal", "a"),
            ("omni-generation", "b"),
            ("omni-operation", "c"),
        ] {
            h.insert(key, s.repeat(32).parse().unwrap());
        }
        h
    }
    #[test]
    fn unknown_generation_must_not_self_authorize() {
        assert!(Fence::default().register(&headers()).is_err());
    }
    #[test]
    fn late_grants_duplicate_operations_and_cross_generation_replays_are_refused() {
        let fence = Fence::default();
        let mut h = headers();
        assert!(fence.register(&HeaderMap::new()).is_ok());
        h.remove("omni-generation");
        assert!(fence.register(&h).is_err());
        let mut h = headers();
        assert!(fence.reserve(&h).unwrap());
        let live = fence.register(&h).unwrap();
        assert!(fence.register(&h).is_err());
        let Stop::Generation(g) = fence.revoke(&h).unwrap() else {
            panic!("not revoked")
        };
        assert!(*live.command.as_ref().unwrap().2.borrow());
        drop(live);
        fence.stopped(&g).unwrap();
        assert!(fence.reserve(&h).is_err());
        h.insert("omni-generation", "d".repeat(32).parse().unwrap());
        assert!(fence.reserve(&h).unwrap());
        assert!(fence.register(&h).is_err());
        h.insert("omni-operation", "e".repeat(32).parse().unwrap());
        assert!(fence.register(&h).is_ok());
        fence.revoke(&h).unwrap();
        assert!(fence.register(&h).is_err());
    }
    #[test]
    fn competing_sessions_cannot_write_or_stop_during_planner_review() {
        let devices = Devices::default();
        let a = devices.attach("desktop", "1");
        let b = devices.attach("desktop", "2");
        let other = devices.attach("other", "3");
        let h = headers();
        assert!(a.reserve(&h).unwrap());
        assert!(other.reserve(&h).unwrap());
        let Stop::Generation(g) = a.revoke(&h).unwrap() else {
            panic!("unexpected revocation")
        };
        assert!(a.release(&h).is_err());
        a.stopped(&g).unwrap();
        assert!(!b.reserve(&h).unwrap());
        assert!(b.register(&h).is_err());
        assert!(b.register(&HeaderMap::new()).is_err());
        assert!(b.revoke(&HeaderMap::new()).is_err());
        a.release(&h).unwrap();
        assert!(b.reserve(&h).unwrap());
        assert!(b.register(&h).is_ok());
        assert!(a.reserve(&h).is_err());
        assert!(other.register(&h).is_ok());
    }

    #[test]
    fn first_remote_request_keeps_its_place_until_withdrawn() {
        let devices = Devices::default();
        let a = devices.attach("desktop", "a");
        let b = devices.attach("desktop", "b");
        let c = devices.attach("desktop", "c");
        let h = headers();
        assert!(a.reserve(&h).unwrap());
        assert!(!b.reserve(&h).unwrap());
        let Stop::Generation(g) = a.revoke(&h).unwrap() else {
            panic!("not revoked")
        };
        a.stopped(&g).unwrap();
        a.release(&h).unwrap();
        assert!(!c.reserve(&h).unwrap());
        b.revoke(&h).unwrap();
        assert!(c.reserve(&h).unwrap());
        assert!(b.reserve(&h).is_err());
    }
}
