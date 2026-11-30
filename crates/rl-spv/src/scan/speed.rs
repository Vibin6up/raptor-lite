//! How fast a candidate for a scan serves filtered blocks (P6-X107).
//!
//! A handshake does not tell: peers that shake hands in 30 ms were measured
//! at 5 blocks/s, and the slowest peer of a scan sets its pace. So before a
//! long scan the candidates are asked for the same blocks, all at once, each
//! on a short connection of its own. The filter that goes with it is EMPTY
//! (no bit set), so no element of the wallet leaves the process here.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rl_p2p::cmd::names;
use rl_p2p::discovery::{FilterLoad, Inv, InvType};
use rl_p2p::framing::Frame;
use rl_p2p::payload::Payload;
use rl_p2p::peer::handshake::{Handshake, HandshakeConfig};
use rl_p2p::peer::transport::{Endpoint, Proxy, Transport, connect};
use rl_primitives::Encodable;
use rl_primitives::encoding::Encoder;
use rl_primitives::hash::Hash256;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout, timeout_at};

use super::tcp::{NODE_BLOOM, build_frame};

/// The blocks each candidate is asked for.
pub(crate) const SPEED_BLOCKS: u64 = 200;
/// A candidate has this long to serve them.
const SERVE_TIME: Duration = Duration::from_secs(2);
/// The check of a scan that is to start ends after this time, connecting
/// included.
pub(crate) const START_TIME: Duration = Duration::from_millis(2500);
/// The same for a running scan, which is worth finding a distant peer for.
pub(crate) const RUNNING_TIME: Duration = Duration::from_secs(5);
/// Once this many candidates served every block...
const ENOUGH: usize = 4;
/// ...the others get this much longer.
const GRACE: Duration = Duration::from_millis(500);
/// A candidate that got less time than this to serve its first block says
/// nothing about its speed.
pub(crate) const LEAST_TIME: Duration = Duration::from_secs(1);
/// How often [`greet`] looks whether it is cut short.
const CUT_POLL: Duration = Duration::from_millis(50);

/// Blocks per 1,000 seconds that are quick (and never slow) whatever the
/// others do: every block within a second. Much faster than that, the way to
/// the peer is measured more than the peer.
const QUICK_RATE: u64 = SPEED_BLOCKS * 1000;

/// The median of `rates`; 0 for none.
pub(crate) fn median(rates: &mut [u64]) -> u64 {
    rates.sort_unstable();
    match rates.len() {
        0 => 0,
        n => (rates[(n - 1) / 2] + rates[n / 2]) / 2,
    }
}

/// What a candidate showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    /// No connection, or none that a scan can use.
    Dead(String),
    /// The time was up before it could show anything.
    NoAnswer,
    /// It served `blocks` blocks in `ms` milliseconds.
    Served { blocks: u64, ms: u64 },
}

impl Probe {
    /// Blocks per 1,000 seconds.
    fn rate(&self) -> Option<u64> {
        match self {
            Probe::Served { blocks, ms } => Some(blocks * 1_000_000 / (*ms).max(1)),
            _ => None,
        }
    }
}

impl std::fmt::Display for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Probe::Dead(e) => f.write_str(e),
            Probe::NoAnswer => f.write_str("no answer"),
            Probe::Served { blocks, ms } => write!(f, "{blocks} blocks in {ms} ms"),
        }
    }
}

/// The candidates by what they showed.
#[derive(Debug, Default)]
pub(crate) struct Ranked {
    /// Not slow: fastest first, with the blocks they serve in 1,000 s.
    pub fast: Vec<(Endpoint, u64)>,
    /// Under a fifth of the group's median (of those that served anything):
    /// fastest first.
    pub slow: Vec<Endpoint>,
    /// They showed nothing.
    pub unknown: Vec<Endpoint>,
    pub dead: Vec<(Endpoint, String)>,
}

impl Ranked {
    /// Rank `probes`. Slow is relative: nobody is when all are equally slow
    /// or the whole group served nothing.
    pub fn new(probes: &[(Endpoint, Probe)]) -> Self {
        let mut rates: Vec<u64> = probes
            .iter()
            .filter_map(|(_, p)| p.rate())
            .filter(|r| *r > 0)
            .collect();
        let median = median(&mut rates);
        let mut out = Self::default();
        let mut slow = Vec::new();
        for (ep, p) in probes {
            match p {
                Probe::Dead(e) => out.dead.push((ep.clone(), e.clone())),
                Probe::NoAnswer => out.unknown.push(ep.clone()),
                Probe::Served { .. } => {
                    let rate = p.rate().unwrap_or(0);
                    let list = match rate < (median / 5).min(QUICK_RATE) {
                        true => &mut slow,
                        false => &mut out.fast,
                    };
                    list.push((ep.clone(), rate));
                }
            }
        }
        out.fast.sort_by_key(|(_, r)| std::cmp::Reverse(*r));
        slow.sort_by_key(|(_, r)| std::cmp::Reverse(*r));
        out.slow = slow.into_iter().map(|(ep, _)| ep).collect();
        out
    }

    /// The ones that serve at least a fifth as fast as the fastest one, or
    /// at [`QUICK_RATE`]: the median cannot tell when most of the group is
    /// slow. Empty when nobody served anything.
    pub fn quick(&self) -> &[(Endpoint, u64)] {
        let best = self.fast.first().map_or(0, |(_, r)| *r);
        let least = (best / 5).clamp(1, QUICK_RATE);
        let n = self.fast.iter().take_while(|(_, r)| *r >= least).count();
        &self.fast[..n]
    }
}

/// What a candidate's task has seen.
#[derive(Default)]
struct Seen {
    dead: Option<String>,
    /// The blocks were asked for.
    asked: Option<Instant>,
    blocks: u64,
    /// The last one came.
    done: Option<Instant>,
}

impl Seen {
    /// The verdict at `now`.
    fn probe(&self, now: Instant) -> Probe {
        if let (Some(e), 0) = (&self.dead, self.blocks) {
            return Probe::Dead(e.clone());
        }
        let Some(asked) = self.asked else {
            return Probe::NoAnswer;
        };
        let took = (self.done.unwrap_or(now) - asked).min(SERVE_TIME);
        if self.blocks == 0 && took < LEAST_TIME {
            return Probe::NoAnswer;
        }
        Probe::Served {
            blocks: self.blocks,
            ms: took.as_millis() as u64,
        }
    }
}

fn lock(seen: &Mutex<Seen>) -> std::sync::MutexGuard<'_, Seen> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ask each of `eps` for the filtered blocks `hashes`, all at once and for
/// `time` at most, and say what each showed (in `eps` order).
pub(crate) async fn probe(
    magic: [u8; 4],
    proxy: Proxy,
    eps: &[Endpoint],
    hashes: &[Hash256],
    time: Duration,
) -> Vec<Probe> {
    let mut until = Instant::now() + time;
    let Some(request) = request(magic, hashes) else {
        return vec![Probe::NoAnswer; eps.len()];
    };
    let request = Arc::new(request);
    let mut tasks = JoinSet::new();
    let seen: Vec<Arc<Mutex<Seen>>> = eps
        .iter()
        .map(|ep| {
            let seen = Arc::new(Mutex::new(Seen::default()));
            let (ep, want) = (ep.clone(), hashes.len());
            let (request, mine) = (Arc::clone(&request), Arc::clone(&seen));
            tasks.spawn(async move {
                let served = serve(magic, proxy, &ep, &request[..], want, &mine).await;
                let full = served.is_ok();
                if let Err(e) = served {
                    lock(&mine).dead = Some(e);
                }
                full
            });
            seen
        })
        .collect();
    let mut full = 0;
    while let Ok(Some(task)) = timeout_at(until, tasks.join_next()).await {
        full += usize::from(matches!(task, Ok(true)));
        if full == ENOUGH && matches!(task, Ok(true)) {
            until = until.min(Instant::now() + GRACE);
        }
    }
    drop(tasks); // aborts what still runs
    let now = Instant::now();
    seen.iter().map(|s| lock(s).probe(now)).collect()
}

/// How long each of `eps` takes to answer a handshake, all asked at once
/// (P6-X107-f1). An error: not within `time`, or no peer a scan can use, or
/// `cut` ended the wait.
pub(crate) async fn greet(
    magic: [u8; 4],
    proxy: Proxy,
    eps: &[Endpoint],
    time: Duration,
    cut: impl Fn() -> bool,
) -> Vec<Result<Duration, String>> {
    let start = Instant::now();
    let mut tasks = JoinSet::new();
    for (i, ep) in eps.iter().cloned().enumerate() {
        tasks.spawn(async move {
            let up = hello(magic, proxy, &ep, time).await;
            (i, up.map(|_| start.elapsed()))
        });
    }
    let mut took = vec![Err("no handshake in time".to_owned()); eps.len()];
    while start.elapsed() < time && !cut() {
        match timeout(CUT_POLL, tasks.join_next()).await {
            Ok(None) => break,
            Ok(Some(Ok((i, up)))) => took[i] = up,
            // Nobody answered since the last look.
            Ok(Some(Err(_))) | Err(_) => {}
        }
    }
    took // the drop of `tasks` aborts what still runs
}

/// `filterload` with an empty filter, and `getdata` for `hashes`.
fn request(magic: [u8; 4], hashes: &[Hash256]) -> Option<[Frame; 2]> {
    let filter = Payload::FilterLoad(FilterLoad {
        data: vec![0; 512],
        n_hash_funcs: 10,
        n_tweak: 1,
        n_flags: 0,
    });
    let blocks = Payload::GetData(
        hashes
            .iter()
            .map(|hash| Inv {
                inv_type: InvType::FilteredBlock,
                hash: *hash,
            })
            .collect(),
    );
    let frame = |command: &str, payload: Payload| {
        let mut enc = Encoder::new();
        payload.encode(&mut enc).ok()?;
        build_frame(magic, command, enc.finish())
    };
    Some([
        frame(names::FILTERLOAD, filter)?,
        frame(names::GETDATA, blocks)?,
    ])
}

/// Connect to `ep` and shake hands, each within `wait`.
async fn hello(
    magic: [u8; 4],
    proxy: Proxy,
    ep: &Endpoint,
    wait: Duration,
) -> Result<Transport, String> {
    let t = connect(ep, proxy, wait)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let mut hs = Handshake::new(t, HandshakeConfig::new(magic));
    let info = hs
        .start(wait)
        .await
        .map_err(|e| format!("handshake: {e}"))?;
    if info.services & NODE_BLOOM == 0 {
        return Err("does not advertise NODE_BLOOM".to_owned());
    }
    Ok(hs.into_inner())
}

/// One candidate: `Ok` when it served all `want` blocks in time.
async fn serve(
    magic: [u8; 4],
    proxy: Proxy,
    ep: &Endpoint,
    request: &[Frame],
    want: usize,
    seen: &Mutex<Seen>,
) -> Result<(), String> {
    // The caller's deadline is shorter.
    let mut t = hello(magic, proxy, ep, RUNNING_TIME * 2).await?;
    for frame in request {
        t.write_frame(frame)
            .await
            .map_err(|e| format!("write: {e}"))?;
    }
    lock(seen).asked = Some(Instant::now());
    let blocks = async {
        for _ in 0..want {
            loop {
                let raw = t.read_frame().await.map_err(|e| format!("read: {e}"))?;
                let frame = Frame::decode(&raw).map_err(|e| format!("frame: {e}"))?;
                if frame.command.as_str() == names::MERKLEBLOCK {
                    break;
                }
            }
            lock(seen).blocks += 1;
        }
        lock(seen).done = Some(Instant::now());
        Ok(())
    };
    match timeout(SERVE_TIME, blocks).await {
        Ok(ended) => ended,
        // Too slow is not dead.
        Err(_) => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tcp::tests::silent_peer_version_bytes;
    use super::*;
    use rl_p2p::cmd::Command;
    use rl_primitives::network::Params;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread::{JoinHandle, sleep, spawn};

    fn ep(i: usize) -> Endpoint {
        Endpoint::new(format!("10.0.{i}.1"), 22)
    }

    /// A group serving these many blocks in two seconds, in order.
    fn rank(blocks: &[u64]) -> Ranked {
        let probes: Vec<(Endpoint, Probe)> = blocks
            .iter()
            .enumerate()
            .map(|(i, b)| (ep(i), served(*b)))
            .collect();
        Ranked::new(&probes)
    }

    fn served(blocks: u64) -> Probe {
        Probe::Served { blocks, ms: 2000 }
    }

    fn order(list: &[(Endpoint, u64)]) -> Vec<Endpoint> {
        list.iter().map(|(ep, _)| ep.clone()).collect()
    }

    #[test]
    fn slow_is_relative_to_the_group() {
        let r = rank(&[300, 40, 200, 0, 100]);
        assert_eq!(order(&r.fast), [ep(0), ep(2), ep(4), ep(1)]);
        assert_eq!(r.slow, [ep(3)], "40 is a fifth and more of 150");
        assert_eq!(order(r.quick()), [ep(0), ep(2), ep(4)]);
        let r = rank(&[300, 2, 310, 290, 60, 40, 320]);
        assert_eq!(r.slow, [ep(5), ep(1)], "under a fifth of 290");
        // Equally slow, nothing served at all, a group of one.
        for group in [&[7, 8, 7, 9][..], &[0, 0, 0], &[3]] {
            assert!(rank(group).slow.is_empty(), "{group:?}");
        }
        assert_eq!(rank(&[7, 8, 7, 9]).quick().len(), 4);
        assert!(rank(&[0, 0, 0]).quick().is_empty());
        // One that answered, the others did not: they are slower than it.
        assert_eq!(rank(&[0, 50, 0]).slow, [ep(0), ep(2)]);
        // Most of the group is slow: the median says nothing, the fastest
        // one does.
        let r = rank(&[200, 10, 9, 8]);
        assert!(r.slow.is_empty());
        assert_eq!(order(r.quick()), [ep(0)]);
        // Who serves all within a second is quick, however far ahead the
        // others are.
        let r = rank(&[90_000, 90_000, 90_000, 500, 400, 300]);
        assert_eq!(r.quick().len(), 5);
        assert_eq!(r.slow, [ep(5)]);
    }

    /// Who showed nothing is neither slow nor dead.
    #[test]
    fn silence_is_not_slowness() {
        let dead = Probe::Dead("gone".to_owned());
        let probes = [
            (ep(0), Probe::NoAnswer),
            (ep(1), served(100)),
            (ep(2), dead),
            (ep(3), served(120)),
        ];
        let r = Ranked::new(&probes);
        assert_eq!(order(&r.fast), [ep(3), ep(1)]);
        assert_eq!(r.unknown, [ep(0)]);
        assert_eq!(r.dead, [(ep(2), "gone".to_owned())]);
        assert!(r.slow.is_empty());
        // Asked too late to tell.
        let now = Instant::now() + Duration::from_secs(60);
        let seen = |ago_ms, blocks| Seen {
            asked: Some(now - Duration::from_millis(ago_ms)),
            blocks,
            ..Seen::default()
        };
        assert_eq!(seen(900, 0).probe(now), Probe::NoAnswer);
        assert_eq!(
            seen(900, 9).probe(now),
            Probe::Served { blocks: 9, ms: 900 }
        );
        assert_eq!(seen(1100, 0).probe(now).rate(), Some(0));
        assert_eq!(seen(9000, 9).probe(now), served(9));
    }

    /// A frame's command and payload.
    type Got = (String, Vec<u8>);

    fn read_frame(s: &mut TcpStream) -> Option<Got> {
        let mut head = [0u8; 24];
        s.read_exact(&mut head).ok()?;
        let command = head[4..16].iter().take_while(|b| **b != 0);
        let command = command.map(|b| char::from(*b)).collect();
        let len = u32::from_le_bytes(head[16..20].try_into().unwrap());
        let mut payload = vec![0; len as usize];
        s.read_exact(&mut payload).ok()?;
        Some((command, payload))
    }

    /// A node that serves `blocks` filtered blocks, one per `gap_ms`, with
    /// other messages between them, and tells every frame it got.
    fn node(blocks: usize, gap_ms: u64) -> (Endpoint, JoinHandle<Vec<Got>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let magic = Params::REGTEST.magic;
        let frame = move |command: &str, payload: Vec<u8>| {
            Frame::new(magic, Command::new(command).unwrap(), payload)
                .unwrap()
                .encode()
        };
        let node = spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            read_frame(&mut s).unwrap();
            s.write_all(&silent_peer_version_bytes(magic)).unwrap();
            let mut got = Vec::new();
            while let Some(f) = read_frame(&mut s) {
                let asked = f.0 == names::GETDATA;
                got.push(f);
                for _ in 0..if asked { blocks } else { 0 } {
                    sleep(Duration::from_millis(gap_ms));
                    let block = frame(names::MERKLEBLOCK, vec![1; 120]);
                    let ping = frame(names::PING, vec![0; 8]);
                    if s.write_all(&[ping, block].concat()).is_err() {
                        break;
                    }
                }
            }
            got
        });
        (Endpoint::new("127.0.0.1".to_owned(), port), node)
    }

    /// The check on the wire: the same blocks of each candidate, under a
    /// filter with no bit set, and nothing else is said. It is over soon
    /// after four have served everything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_check_asks_all_at_once_under_an_empty_filter() {
        let nodes = [
            node(20, 0),
            node(20, 100),
            node(20, 0),
            node(0, 0),
            node(20, 0),
            node(20, 0),
        ];
        let mut eps: Vec<Endpoint> = nodes.iter().map(|(ep, _)| ep.clone()).collect();
        // One that hangs up at once.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        eps.push(Endpoint::new("127.0.0.1".to_owned(), port));
        spawn(move || drop(listener.accept()));
        let hashes: Vec<Hash256> = (0..20).map(|i| Hash256::from_stored([i; 32])).collect();
        let begin = Instant::now();
        let shown = probe(
            Params::REGTEST.magic,
            Proxy::None,
            &eps,
            &hashes,
            START_TIME,
        )
        .await;
        assert!(begin.elapsed() < START_TIME, "{:?}", begin.elapsed());
        for i in [0, 2, 4, 5] {
            assert!(
                matches!(shown[i], Probe::Served { blocks: 20, ms } if ms < 400),
                "{shown:?}"
            );
        }
        assert!(
            matches!(
                shown[1],
                Probe::Served {
                    blocks: 1..20,
                    ms: 400..
                }
            ),
            "{shown:?}"
        );
        assert_eq!(shown[3], Probe::NoAnswer, "half a second tells nothing");
        assert!(matches!(shown[6], Probe::Dead(_)), "{shown:?}");

        let mut filter = vec![0xfd, 0x00, 0x02];
        filter.extend([0; 512]);
        filter.extend([10, 0, 0, 0, 1, 0, 0, 0, 0]);
        let mut blocks = vec![20];
        for i in 0..20u8 {
            blocks.extend(3u32.to_le_bytes());
            blocks.extend([i; 32]);
        }
        for (_, node) in nodes {
            let got = node.join().unwrap();
            let names: Vec<&str> = got.iter().map(|(c, _)| c.as_str()).collect();
            assert_eq!(names, ["verack", "filterload", "getdata"]);
            assert_eq!(got[1].1, filter);
            assert_eq!(got[2].1, blocks);
        }
    }
}
