//! OTD / OTC / OTD+TC 学习器（TDL2048+ 同族方法的零依赖 Rust 实现）。
//!
//! 方法出处：Hung Guei, Lung-Pin Chen, I-Chen Wu,
//! "Optimistic Temporal Difference Learning for 2048"（IEEE TG 2021,
//! arXiv:2111.11090），框架参考 moporgic/TDL2048（MIT）。要点：
//!
//! - **乐观初始化（OI）**：网络特征权重初始化为 `Vinit / m`（m = 元组数，此处 8），
//!   未访问状态的估值偏高，贪心策略会主动探索；被访问后估值回落，转而探索
//!   其它少访问状态（论文式 (12)，`LUT[i] <- Vinit/m`）。
//! - **TC（temporal coherence）**：每个权重维护 `E`（δ 累计）与 `A`（|δ| 累计），
//!   有效学习率按 `β = |E|/A` 调制（Jaśkowski 2015；论文式 (7)-(9)）——
//!   更新方向反复翻转的权重自动减速，一致方向的权重保持全速。
//! - **OTD+TC 两阶段**：先 OTD（固定 α，充分探索），后 TC 微调（快速收敛）。
//!   `Ptc` 为 TC 阶段占训练总量的比例（论文默认 10%）。
//! - **多阶段（multistage）**：整局按"本局最高块达到阈值"切阶段，各阶段
//!   独立权重表（TDL2048 的 `-@`），缓解大块状态训练不足。
//!
//! **并行训练（多线程）**：与 TDL2048 的 lock-free optimistic 并行同思路——
//! 所有线程**共享同一张权重表**，读用 `AtomicU32`（Relaxed）位模式加载 f32，
//! 写用读-改-写循环（fetch_update，Relaxed）。
//! TD 学习率很小（α·δ/8 量级），写冲突概率极低，丢失个别更新对收敛无影响
//! （Hogwild!，Niu et al. 2014 论证过无锁并行 SGD 的收敛性）。
//! TC 统计 E/A 同样无锁维护——两个计数器分别原子累加，β 用两次独立读出的
//! 近似值计算，误差在下次更新中自校正。各线程独立 RNG（种子错开），无锁也无等待。
//!
//! 本实现与 TDL2048+ 的差距（如实声明）：元组网络是 4x4 行列 8 元组
//! （等价 Yeh 4x6-tuple 的行列特例），不是 Matsuzaki 8x6-tuple；
//! 训练目标是"单机零依赖可用"，不追求论文 SOTA 配置（100M 局、
//! 8x6 网络、20 线程 SHM 无锁共享）。

use std::sync::atomic::{AtomicU32, Ordering};

use crate::board::{self, MoveTables};

/// 元组数：4 行 + 4 列共享一张 65536 项表。
pub const TUPLES: usize = 8;
/// 权重表大小（2^16 行编码）。
pub const TABLE: usize = 65536;

#[inline]
fn bits_f32(x: u32) -> f32 {
    f32::from_bits(x)
}

/// 原子 f32 槽：无锁读写的最小单元。
#[derive(Default)]
struct AtomicF32(AtomicU32);

impl AtomicF32 {
    fn new(v: f32) -> Self {
        AtomicF32(AtomicU32::new(v.to_bits()))
    }

    #[inline]
    fn load(&self) -> f32 {
        bits_f32(self.0.load(Ordering::Relaxed))
    }

    /// 无锁加法：读-改-写循环，冲突时重试（fetch_update 语义）。
    /// 学习率小、冲突率低，循环几乎总是一轮完成。
    #[inline]
    fn fetch_add(&self, d: f32) {
        let mut cur = self.0.load(Ordering::Relaxed);
        loop {
            let new = (bits_f32(cur) + d).to_bits();
            match self
                .0
                .compare_exchange_weak(cur, new, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(c) => cur = c,
            }
        }
    }
}

/// 单阶段共享网络：原子权重 + 原子 TC 统计（E/A）。
/// 内存：65536 × (4+4+4) = 768KB / 阶段。
pub struct StageNet {
    w: Vec<AtomicF32>,
    e: Vec<AtomicF32>,
    a: Vec<AtomicF32>,
}

impl StageNet {
    fn filled(v: f32) -> Self {
        StageNet {
            w: (0..TABLE).map(|_| AtomicF32::new(v)).collect(),
            e: (0..TABLE).map(|_| AtomicF32::new(0.0)).collect(),
            a: (0..TABLE).map(|_| AtomicF32::new(0.0)).collect(),
        }
    }

    fn zeroed() -> Self {
        Self::filled(0.0)
    }

    /// 快照为普通 Vec（存盘/评估/测试用）。
    fn snapshot_w(&self) -> Vec<f32> {
        self.w.iter().map(|x| x.load()).collect()
    }
}

/// 阶段判定：按"当前局面最大块 rank"。
/// 单阶段 = 阈值表为空；两阶段（默认）= 第二阶段从 rank >= 13（8192）起。
pub struct Stages {
    /// 阶段起始 rank（升序，不含 0）。空 = 单阶段。
    pub thresholds: Vec<u16>,
    nets: Vec<StageNet>,
}

impl Stages {
    pub fn new(thresholds: Vec<u16>, vinit: f32) -> Self {
        let n = thresholds.len() + 1;
        Stages {
            thresholds,
            nets: (0..n)
                .map(|_| StageNet::filled(vinit / TUPLES as f32))
                .collect(),
        }
    }

    pub fn single(vinit: f32) -> Self {
        Self::new(vec![], vinit)
    }

    /// 当前阶段号：最高块越过几个阈值就在第几阶段。
    pub fn stage_of(&self, b: u64) -> usize {
        let mt = board::max_rank(b);
        let mut s = 0usize;
        for &t in &self.thresholds {
            if mt >= t {
                s += 1;
            }
        }
        s
    }

    pub fn stage_count(&self) -> usize {
        self.nets.len()
    }

    /// V(board) = Σ 8 元组查表（4 行 + 4 列）。多线程安全（只读原子）。
    pub fn v(&self, b: u64) -> f32 {
        let net = &self.nets[self.stage_of(b)];
        let t = board::transpose(b);
        let w = &net.w;
        (w[(b & 0xFFFF) as usize].load()
            + w[((b >> 16) & 0xFFFF) as usize].load()
            + w[((b >> 32) & 0xFFFF) as usize].load()
            + w[((b >> 48) & 0xFFFF) as usize].load())
            + (w[(t & 0xFFFF) as usize].load()
                + w[((t >> 16) & 0xFFFF) as usize].load()
                + w[((t >> 32) & 0xFFFF) as usize].load()
                + w[((t >> 48) & 0xFFFF) as usize].load())
    }

    /// afterstate 的 8 个元组索引。
    #[inline]
    fn tuple_indices(b: u64) -> [usize; 8] {
        let t = board::transpose(b);
        [
            (b & 0xFFFF) as usize,
            ((b >> 16) & 0xFFFF) as usize,
            ((b >> 32) & 0xFFFF) as usize,
            ((b >> 48) & 0xFFFF) as usize,
            (t & 0xFFFF) as usize,
            ((t >> 16) & 0xFFFF) as usize,
            ((t >> 32) & 0xFFFF) as usize,
            ((t >> 48) & 0xFFFF) as usize,
        ]
    }

    /// TD(0) 更新（afterstate，均摊 δ/8）。无锁，多线程共享安全。
    pub fn update_td(&self, b: u64, delta: f32, alpha: f32) {
        let net = &self.nets[self.stage_of(b)];
        let d = alpha * delta / TUPLES as f32;
        for i in Self::tuple_indices(b) {
            net.w[i].fetch_add(d);
        }
    }

    /// TC 更新：β = |E|/A 调制（Jaśkowski；论文式 (7)-(9)）。
    /// E/A 原子累加，β 由两次独立读出近似（误差下次更新自校正）。无锁。
    pub fn update_tc(&self, b: u64, delta: f32, alpha: f32) {
        let net = &self.nets[self.stage_of(b)];
        let d = alpha * delta / TUPLES as f32;
        for i in Self::tuple_indices(b) {
            // 先累计统计再取 β（与 TDL2048 的顺序一致：本轮 δ 计入 E/A）
            net.e[i].fetch_add(delta);
            net.a[i].fetch_add(delta.abs());
            let (e, a) = (net.e[i].load(), net.a[i].load());
            let beta = if a > 0.0 { (e.abs() / a).min(1.0) } else { 1.0 };
            net.w[i].fetch_add(beta * d);
        }
    }

    /// 序列化：返回 (阈值数, 各阶段权重表快照字符串)。
    pub fn to_json_parts(&self) -> (usize, Vec<String>) {
        let tables: Vec<String> = self
            .nets
            .iter()
            .map(|net| {
                let snap = net.snapshot_w();
                let mut s = String::with_capacity(TABLE * 8);
                s.push('[');
                for (i, x) in snap.iter().enumerate() {
                    if i > 0 {
                        s.push(',');
                    }
                    s.push_str(&format!("{:.4}", x));
                }
                s.push(']');
                s
            })
            .collect();
        (self.thresholds.len(), tables)
    }

    /// 从快照恢复（resume / load_stages 用）。
    pub fn from_tables(thresholds: Vec<u16>, tables: &[Vec<f32>]) -> Option<Self> {
        if tables.is_empty() || tables.len() != thresholds.len() + 1 {
            return None;
        }
        let mut nets = Vec::with_capacity(tables.len());
        for t in tables {
            if t.len() != TABLE {
                return None;
            }
            let mut n = StageNet::zeroed();
            for (slot, &v) in n.w.iter_mut().zip(t.iter()) {
                *slot = AtomicF32::new(v);
            }
            nets.push(n);
        }
        Some(Stages { thresholds, nets })
    }

    /// 诊断用：第 0 阶段某权重的当前值（测试/统计）。
    pub fn debug_w(&self, stage: usize, idx: usize) -> f32 {
        self.nets[stage].w[idx].load()
    }
}

/// 学习模式。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// 乐观 TD（固定 α）
    Otd,
    /// 乐观 TC（α 通常 1.0，β 自适应调制）
    Otc,
    /// 先 OTD 后 TC 两阶段（Ptc = TC 占比）
    OtdTc,
}

/// 一局自博弈 + 学习更新（写共享网络，无锁多线程安全）。
/// 返回 (局分, 最大 rank, 步数)。
pub fn play_and_learn(
    nets: &Stages,
    t: &MoveTables,
    rng: &mut board::Rng,
    mode: Mode,
    alpha: f32,
    eps: f32,
) -> (u64, u16, u64) {
    let mut b = 0u64;
    b = crate::engine::spawn_tile(b, rng);
    b = crate::engine::spawn_tile(b, rng);

    let mut score = 0u64;
    let mut moves = 0u64;
    loop {
        let mut opts: [(u64, u32, f32); 4] = [(0, 0, 0.0); 4];
        let mut n = 0usize;
        for dir in 0..4usize {
            let (nb, gained, moved) = t.move_board(b, dir);
            if moved {
                opts[n] = (nb, gained, nets.v(nb));
                n += 1;
            }
        }
        if n == 0 {
            break; // 死局
        }
        let pick = if rng.below(1000) < (eps * 1000.0) as u64 {
            rng.below(n as u64) as usize
        } else {
            (0..n)
                .max_by(|&x, &y| {
                    opts[x]
                        .2
                        .partial_cmp(&opts[y].2)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap_or(0)
        };
        let (after, gained, q_as) = opts[pick];
        score += gained as u64;
        moves += 1;

        let s2 = crate::engine::spawn_tile(after, rng);
        let mut next_best = f32::NEG_INFINITY;
        let mut alive = false;
        for dir in 0..4usize {
            let (nb, _, moved) = t.move_board(s2, dir);
            if moved {
                alive = true;
                let v = nets.v(nb);
                if v > next_best {
                    next_best = v;
                }
            }
        }
        let target = if alive {
            gained as f32 + next_best
        } else {
            gained as f32
        };
        let delta = target - q_as;

        match mode {
            Mode::Otd => nets.update_td(after, delta, alpha),
            Mode::Otc | Mode::OtdTc => nets.update_tc(after, delta, alpha),
        }

        b = s2;
        if !t.can_move(b) {
            break;
        }
    }
    (score, board::max_rank(b), moves)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn optimistic_init_distributed() {
        let s = Stages::single(80_000.0);
        // Vinit/m 均摊到每个权重
        assert!((s.debug_w(0, 0) - 80_000.0 / 8.0).abs() < 1e-3);
        // 空盘所有行索引都是 0 → V = 8*w[0] = Vinit
        assert!((s.v(0) - 80_000.0).abs() < 1.0);
    }

    #[test]
    fn stage_routing() {
        let s = Stages::new(vec![13], 0.0); // 8192 起进第二阶段
        assert_eq!(s.stage_count(), 2);
        let small = board::set_nibble(0, 0, 11); // 2048
        let big = board::set_nibble(0, 0, 13); // 8192
        assert_eq!(s.stage_of(small), 0);
        assert_eq!(s.stage_of(big), 1);
    }

    #[test]
    fn tc_beta_modulates() {
        // 一致方向更新：β 应接近 1
        let s = Stages::single(0.0);
        let b = board::set_nibble(0, 0, 1);
        for _ in 0..10 {
            s.update_tc(b, 1.0, 0.1);
        }
        let w_consistent = s.debug_w(0, 0);
        // 反复翻转：β 应显著减小（E 抵消，A 累加）
        let s2 = Stages::single(0.0);
        for i in 0..10 {
            let d = if i % 2 == 0 { 1.0 } else { -1.0 };
            s2.update_tc(b, d, 0.1);
        }
        assert!(
            s2.debug_w(0, 0).abs() < w_consistent,
            "翻转更新的权重增量 ({}) 应小于一致方向 ({})",
            s2.debug_w(0, 0),
            w_consistent
        );
    }

    #[test]
    fn td_update_splits_delta() {
        let s = Stages::single(0.0);
        let b = board::set_nibble(0, 0, 1);
        s.update_td(b, 8.0, 1.0);
        // δ=8 均摊到 8 个元组，每元组 +1。b 的索引表 = [1,0,0,0, 1,0,0,0]
        // （行0=1，行1..3=0；转置同形）：w[0] 被加 6 次 = 6，w[1] 加 2 次 = 2
        assert!(
            (s.debug_w(0, 0) - 6.0).abs() < 1e-4,
            "w[0]={}",
            s.debug_w(0, 0)
        );
        assert!(
            (s.debug_w(0, 1) - 2.0).abs() < 1e-4,
            "w[1]={}",
            s.debug_w(0, 1)
        );
    }

    #[test]
    fn snapshot_and_restore_roundtrip() {
        let s = Stages::single(80_000.0);
        let t = MoveTables::new();
        let mut rng = board::Rng::new(7);
        for _ in 0..20 {
            play_and_learn(&s, &t, &mut rng, Mode::Otd, 0.1, 0.01);
        }
        let (_, tables) = s.to_json_parts();
        let snap: Vec<Vec<f32>> = tables
            .iter()
            .map(|j| {
                j.trim_start_matches('[')
                    .trim_end_matches(']')
                    .split(',')
                    .map(|x| x.parse::<f32>().unwrap())
                    .collect()
            })
            .collect();
        let restored = Stages::from_tables(vec![], &snap).unwrap();
        // 恢复后估值应与原网络一致（保留 4 位小数的精度内）
        let test = board::set_nibble(board::set_nibble(0, 0, 5), 9, 3);
        assert!((s.v(test) - restored.v(test)).abs() < 0.5);
    }

    #[test]
    fn learning_progresses_across_chunks() {
        // 关键回归测试（修复"resume 后最大值不变"）：
        // 相同种子下，连续训 2x1000 局的网络必须比只训 1000 局的更强。
        let t = MoveTables::new();
        let eval_seed = board::Rng::new(999);
        let mut rng = board::Rng::new(1);
        let s1 = Stages::single(80_000.0);
        for _ in 0..1000 {
            play_and_learn(&s1, &t, &mut rng, Mode::Otd, 0.1, 0.01);
        }
        let s2 = Stages::single(80_000.0);
        let mut rng2 = board::Rng::new(1);
        for _ in 0..2000 {
            play_and_learn(&s2, &t, &mut rng2, Mode::Otd, 0.1, 0.01);
        }
        // 贪心（无学习）对同一评估序列的平均分：s2 应不低于 s1
        let mut ev1 = eval_seed.clone_seed();
        let mut ev2 = eval_seed.clone_seed();
        let (mut a, mut bq) = (0u64, 0u64);
        for _ in 0..30 {
            a += greedy_score(&s1, &t, &mut ev1);
            bq += greedy_score(&s2, &t, &mut ev2);
        }
        assert!(
            bq >= a,
            "2000 局 ({}) 应不弱于 1000 局 ({})——学习必须随局数积累",
            bq / 30,
            a / 30
        );
    }

    /// 纯贪心对局（只估值不更新），用于评估网络质量。
    fn greedy_score(nets: &Stages, t: &MoveTables, rng: &mut board::Rng) -> u64 {
        let mut b = crate::engine::spawn_tile(0, rng);
        b = crate::engine::spawn_tile(b, rng);
        let mut score = 0u64;
        loop {
            let mut best: Option<(u64, u32, f32)> = None;
            for dir in 0..4usize {
                let (nb, gained, moved) = t.move_board(b, dir);
                if moved {
                    let v = nets.v(nb);
                    if best.is_none() || v > best.unwrap().2 {
                        best = Some((nb, gained, v));
                    }
                }
            }
            match best {
                Some((nb, gained, _)) => {
                    score += gained as u64;
                    b = crate::engine::spawn_tile(nb, rng);
                    if !t.can_move(b) {
                        break;
                    }
                }
                None => break,
            }
        }
        score
    }

    #[test]
    fn shared_net_multithread_progress() {
        // 并行训练的核心保证：共享网络 + 无锁更新，多线程学习的积累必须
        // 不逊于单线程同局数（Hogwild）。跑 2 线程 2x1500 局 vs 单线程 1500 局。
        let t = Arc::new(MoveTables::new());
        let shared = Arc::new(Stages::single(80_000.0));
        std::thread::scope(|s| {
            for ti in 0..2u64 {
                let shared = Arc::clone(&shared);
                let t = Arc::clone(&t);
                s.spawn(move || {
                    let mut rng = board::Rng::new(1000 + ti);
                    for _ in 0..1500 {
                        play_and_learn(&shared, &t, &mut rng, Mode::Otd, 0.1, 0.01);
                    }
                });
            }
        });
        // 单线程基线
        let solo = Stages::single(80_000.0);
        let mut rng = board::Rng::new(1000);
        for _ in 0..1500 {
            play_and_learn(&solo, &t, &mut rng, Mode::Otd, 0.1, 0.01);
        }
        // 共享网络的权重总变化量应明显大于单线程 1500 局（两倍更新量）
        let diff_shared: f32 = (0..TABLE)
            .step_by(97)
            .map(|i| (shared.debug_w(0, i) - 80_000.0 / 8.0).abs())
            .sum();
        let diff_solo: f32 = (0..TABLE)
            .step_by(97)
            .map(|i| (solo.debug_w(0, i) - 80_000.0 / 8.0).abs())
            .sum();
        assert!(
            diff_shared > diff_solo * 1.5,
            "2 线程共享网络的更新量 ({}) 应明显大于单线程 ({})",
            diff_shared,
            diff_solo
        );
    }
}
