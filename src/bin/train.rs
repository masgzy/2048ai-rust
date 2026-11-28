//! train —— TD 强化学习自博弈训练器（OTD / OTC / OTD+TC，多线程，时间预算）。
//!
//! 方法族与 TDL2048+（moporgic/TDL2048，Guei et al. IEEE TG 2021）同源：
//! - 乐观初始化（OI）：`--vinit`（默认 80000，论文 8x6 网络最优区间 80k~320k
//!   折中），均摊到 8 个元组权重；
//! - TC 学习：β = |E|/A 逐权重调制学习率；
//! - OTD+TC：`--ptc 0.1` 表示最后 10% 局数切到 TC 微调（论文配方）；
//! - 多阶段：`--stages 8192`（默认，两阶段）或 `--stages 8192,16384`（三阶段）；
//! - 多线程：`--threads N`，所有线程共享同一张权重表做无锁原子更新
//!   （Hogwild / TDL2048 lock-free optimistic 并行，见 `learn` 模块）。
//!
//! 长时训练（CI / 挂机）支持：
//! - `--time-minutes M`：软时限，到点后停止开新局、存档退出（默认 0 = 不限）；
//! - `--games 0`：不限局数，训到时间预算用完（须搭配 `--time-minutes`）；
//! - 定期存档：每 `--save-minutes` 分钟（默认 5，0 = 关闭）把权重写进
//!   `<out>.tmp` 再原子改名，任何时刻被 kill 都不丢已完成进度；
//! - 进度输出按时间触发：每 `--progress` 秒一行（默认 60，0 = 运行期静默），
//!   长跑日志不会撑爆 Actions 显示。
//!
//! resume 语义：
//! - 权重文件里的 `games` 为**累计**局数，续训在累计值上继续加；
//! - 续训的 RNG 种子按累计局数错开，避免重放上一次运行的同一批对局
//!   （曾导致"最大值一直不变"的 bug 之一）；
//! - OTD→TC 的切换点按总目标（累计局数 + 本轮局数）计算，
//!   分段续训与一次跑完等价。
//!
//! 输出着色：Catppuccin（Mocha/Latte），降级链见 `color` 模块。
//!
//! 运行 `train --help` 查看全部参数。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ai2048::board::{MoveTables, Rng};
use ai2048::color::{self, ColorMode, Theme};
use ai2048::learn::{self, Mode, Stages};

const USAGE: &str = "\
用法: train [选项]
  --games N        目标局数（默认 1000；0 = 不限，训满 --time-minutes 为止）
  --time-minutes M 软时限（分钟），到点停止开新局、存档退出（默认 0 = 不限）
  --threads N      并行线程数（默认 1；所有线程共享网络无锁更新）
  --mode M         学习器: otd | otc | otd-tc（默认 otd-tc，即 OTD+TC）
  --vinit X        乐观初始化值 Vinit，0 关闭（默认 80000）
  --ptc X          OTD+TC 中 TC 微调阶段占比 0~1（默认 0.1）
  --alpha X        学习率（OTD 默认 0.1；OTC 建议 1.0，由 β 调制）
  --eps X          ε-greedy 探索概率（默认 0.01；OI 已提供隐式探索）
  --stages L       多阶段阈值（块值）：如 8192 或 8192,16384；空串=单阶段
                   （默认 8192，即两阶段）
  --out PATH       权重输出文件（默认 weights.json）
  --save-minutes M 定期存档间隔（分钟，默认 5；0 = 关闭定期存档）
  --progress S     进度行间隔秒数（默认 60；0 = 运行期完全静默）
  --resume PATH    从已有权重文件继续训练（games 累计；种子按进度错开）
  --seed N         随机种子（默认 1；resume 时自动按累计局数错开）
  --theme T        配色口味: mocha | latte（默认 mocha，亦受 CLI_THEME 影响）
  --color C        颜色开关: auto | always | never（降级链见 README）
  --version, -V    显示版本
  --help, -h       显示本帮助";

/// 块值 → rank（log2）。8192 → 13。
fn value_to_rank(v: u64) -> Option<u16> {
    if v.count_ones() != 1 || v < 4 {
        return None;
    }
    Some(v.trailing_zeros() as u16)
}

fn parse_stages(spec: &str) -> Result<Vec<u16>, String> {
    if spec.trim().is_empty() {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    for part in spec.split(',') {
        let v: u64 = part
            .trim()
            .parse()
            .map_err(|_| format!("--stages 的值非法: {}", part))?;
        let r =
            value_to_rank(v).ok_or_else(|| format!("--stages 的值必须是 >=4 的 2 的幂: {}", v))?;
        if !(4..=15).contains(&r) {
            return Err(format!("--stages 阈值须在 16..32768 之间: {}", v));
        }
        out.push(r);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

struct Opts {
    games: u64,
    time_minutes: u64,
    threads: usize,
    mode: Mode,
    vinit: f32,
    ptc: f32,
    alpha: f32,
    eps: f32,
    stages: Vec<u16>,
    out: String,
    save_minutes: u64,
    progress_secs: u64,
    resume: Option<String>,
    seed: u64,
}

/// 存档：写 `<path>.tmp` 再原子改名，任何时刻中断都不留半写文件。
fn save(path: &str, nets: &Stages, games_total: u64, quiet: bool) {
    let tmp = format!("{}.tmp", path);
    let (n_stages, tables) = nets.to_json_parts();
    let mut s = String::with_capacity(65536 * 8 * (n_stages + 1));
    s.push_str("{\"magic\":\"ai2048-td\",\"games\":");
    s.push_str(&games_total.to_string());
    if n_stages > 0 {
        s.push_str(",\"stages\":[");
        for (i, &t) in nets.thresholds.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&(1u64 << t).to_string());
        }
        s.push_str("],\"tables\":[");
        for (i, t) in tables.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(t);
        }
        s.push_str("]}");
    } else {
        s.push_str(",\"table\":");
        s.push_str(&tables[0]);
        s.push('}');
    }
    let write = || std::fs::write(&tmp, &s).and_then(|()| std::fs::rename(&tmp, path));
    match write() {
        Ok(()) => {
            if !quiet {
                color::println_ok(&format!("已保存 {}（累计 {} 局）", path, games_total));
            }
        }
        Err(e) => color::println_err(&format!("保存 {} 失败: {}", path, e)),
    }
}

/// 从权重文件读累计局数（resume 进度）。
fn read_total_games(path: &str) -> u64 {
    match std::fs::read_to_string(path) {
        Ok(text) => ai2048::json::Json::parse(&text)
            .ok()
            .and_then(|j| j.get("games").and_then(|v| v.as_f64()))
            .map(|g| g as u64)
            .unwrap_or(0),
        Err(_) => 0,
    }
}

/// 工作线程共用的运行时状态。
struct Shared {
    nets: Stages,
    tables: MoveTables,
    done: AtomicU64,      // 本轮已完成局数
    score_sum: AtomicU64, // 本轮总分（原子累加，展示用）
    best: AtomicU64,
    n2048: AtomicU64,
    n8192: AtomicU64,
    stop: AtomicBool,
}

fn main() {
    let mut o = Opts {
        games: 1000,
        time_minutes: 0,
        threads: 1,
        mode: Mode::OtdTc,
        vinit: 80_000.0,
        ptc: 0.1,
        alpha: 0.1,
        eps: 0.01,
        stages: vec![13],
        out: String::from("weights.json"),
        save_minutes: 5,
        progress_secs: 60,
        resume: None,
        seed: 1,
    };
    let mut cli_color = ColorMode::Auto;
    let mut cli_theme: Option<Theme> = None;
    let mut stages_spec = String::from("8192");

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("参数 {} 缺少取值", a));
        match a.as_str() {
            "--games" => o.games = parse_or_exit(&value(), 1000),
            "--time-minutes" => o.time_minutes = parse_or_exit(&value(), 0),
            "--threads" => o.threads = parse_or_exit(&value(), 1),
            "--mode" => {
                o.mode = match value().as_deref() {
                    Ok("otd") => Mode::Otd,
                    Ok("otc") => Mode::Otc,
                    Ok("otd-tc") | Ok("otdtc") => Mode::OtdTc,
                    Ok(x) => {
                        eprintln!("--mode 须为 otd | otc | otd-tc，当前 {}", x);
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("{}", e);
                        std::process::exit(2);
                    }
                }
            }
            "--vinit" => o.vinit = parse_or_exit(&value(), 80_000.0),
            "--ptc" => {
                o.ptc = parse_or_exit(&value(), 0.1);
                if !(0.0..=1.0).contains(&o.ptc) {
                    eprintln!("--ptc 须在 0~1 之间");
                    std::process::exit(2);
                }
            }
            "--alpha" => o.alpha = parse_or_exit(&value(), 0.1),
            "--eps" => o.eps = parse_or_exit(&value(), 0.01),
            "--stages" => stages_spec = value().unwrap_or_default(),
            "--out" => o.out = value().unwrap_or_default(),
            "--save-minutes" => o.save_minutes = parse_or_exit(&value(), 5),
            "--progress" => o.progress_secs = parse_or_exit(&value(), 60),
            "--resume" => o.resume = value().ok(),
            "--seed" => o.seed = parse_or_exit(&value(), 1),
            "--theme" => {
                cli_theme = Some(match value().as_deref() {
                    Ok("mocha") | Ok("dark") => Theme::Mocha,
                    Ok("latte") | Ok("light") => Theme::Latte,
                    Ok(x) => {
                        eprintln!("--theme 须为 mocha | latte，当前 {}", x);
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("{}", e);
                        std::process::exit(2);
                    }
                })
            }
            "--color" => {
                cli_color = match value().as_deref() {
                    Ok("auto") => ColorMode::Auto,
                    Ok("always") => ColorMode::On,
                    Ok("never") => ColorMode::Off,
                    Ok(x) => {
                        eprintln!("--color 须为 auto | always | never，当前 {}", x);
                        std::process::exit(2);
                    }
                    Err(e) => {
                        eprintln!("{}", e);
                        std::process::exit(2);
                    }
                }
            }
            "--version" | "-V" => {
                println!("train {}（ai2048）", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!("{}", USAGE);
                return;
            }
            other => {
                eprintln!("未知参数 {}\n\n{}", other, USAGE);
                std::process::exit(2);
            }
        }
    }
    if o.threads == 0 {
        eprintln!("--threads 必须大于 0\n\n{}", USAGE);
        std::process::exit(2);
    }
    if o.games == 0 && o.time_minutes == 0 {
        eprintln!(
            "--games 0（不限局数）必须搭配 --time-minutes，否则永不停止\n\n{}",
            USAGE
        );
        std::process::exit(2);
    }
    o.stages = match parse_stages(&stages_spec) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{}\n\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    // OTC 模式默认 α=1.0（论文：TC 需要更大初始学习率，由 β 调制）
    if o.mode == Mode::Otc && o.alpha == 0.1 {
        o.alpha = 1.0;
    }

    color::init(cli_color, cli_theme);

    // resume：加载权重与累计局数；种子按累计局数错开，避免重放同一批对局
    let mut games_done = 0u64;
    let nets = match &o.resume {
        Some(p) => match ai2048::eval::load_stages(p) {
            Ok(x) => {
                games_done = read_total_games(p);
                color::println_info(&format!(
                    "从 {} 恢复（已累计 {} 局，{} 阶段）",
                    p,
                    games_done,
                    x.stage_count()
                ));
                x
            }
            Err(e) => {
                color::println_warn(&format!("恢复失败: {}（从头开始）", e));
                Stages::new(o.stages.clone(), o.vinit)
            }
        },
        None => Stages::new(o.stages.clone(), o.vinit),
    };

    // 目标局数：--games 0 = 不限（由时间预算决定）；resume 时在累计值上继续
    let target_games: Option<u64> = if o.games > 0 {
        Some(games_done + o.games)
    } else {
        None
    };
    // OTD→TC 切换点：有明确目标时按总目标算（分段续训与一次跑完等价）。
    let tc_switch: u64 = match (o.mode, target_games) {
        (Mode::OtdTc, Some(t)) => games_done + ((t - games_done) as f32 * (1.0 - o.ptc)) as u64,
        (Mode::OtdTc, None) => u64::MAX, // 不限局数：全程 OTD，靠显式 --mode otc 续训收尾
        _ => 0,
    };

    let mode_name = match o.mode {
        Mode::Otd => "OTD",
        Mode::Otc => "OTC",
        Mode::OtdTc => "OTD+TC",
    };
    println!("{}", color::title(&format!("ai2048 训练器 {}", mode_name)));
    println!(
        "  {}",
        color::muted(&format!(
            "目标 {} 线程 {} 时限 {} 分钟 α {} eps {} Vinit {} Ptc {} 阶段 {:?} 种子 {}（累计起点 {} 局）",
            target_games
                .map(|t| t.to_string())
                .unwrap_or_else(|| "不限".into()),
            o.threads,
            o.time_minutes,
            o.alpha,
            o.eps,
            o.vinit,
            o.ptc,
            o.stages,
            o.seed,
            games_done
        ))
    );

    let shared = Arc::new(Shared {
        nets,
        tables: MoveTables::new(),
        done: AtomicU64::new(0),
        score_sum: AtomicU64::new(0),
        best: AtomicU64::new(0),
        n2048: AtomicU64::new(0),
        n8192: AtomicU64::new(0),
        stop: AtomicBool::new(false),
    });

    let start = Instant::now();
    let deadline = if o.time_minutes > 0 {
        Some(start + Duration::from_secs(o.time_minutes * 60))
    } else {
        None
    };
    let progress_every = Duration::from_secs(o.progress_secs.max(1));
    let save_every = Duration::from_secs(o.save_minutes * 60);
    let quiet = o.progress_secs == 0;

    // 工作线程：共享网络无锁更新（Hogwild）。种子错开避免线程间重放。
    std::thread::scope(|scope| {
        for ti in 0..o.threads {
            let sh = Arc::clone(&shared);
            let alpha = o.alpha;
            let eps = o.eps;
            let base_seed = o
                .seed
                .wrapping_add(games_done)
                .wrapping_add(0x9E37_79B9_u64.wrapping_mul(ti as u64 + 1));
            scope.spawn(move || {
                let mut rng = Rng::new(base_seed);
                loop {
                    if sh.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let done = sh.done.load(Ordering::Relaxed);
                    let total = games_done + done;
                    if let Some(t) = target_games {
                        if total >= t {
                            break;
                        }
                    }
                    // OTD+TC：按全局累计局数切阶段
                    let mode = match o.mode {
                        Mode::OtdTc if total >= tc_switch => Mode::Otc,
                        m => m,
                    };
                    let (score, max_rank, _) =
                        learn::play_and_learn(&sh.nets, &sh.tables, &mut rng, mode, alpha, eps);
                    sh.done.fetch_add(1, Ordering::Relaxed);
                    sh.score_sum.fetch_add(score, Ordering::Relaxed);
                    sh.best.fetch_max(score, Ordering::Relaxed);
                    if max_rank >= 11 {
                        sh.n2048.fetch_add(1, Ordering::Relaxed);
                    }
                    if max_rank >= 13 {
                        sh.n8192.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }

        // 主线程：进度 + 定期存档 + 软时限（不参与训练，保持计时精确）
        let mut last_progress = Instant::now();
        let mut last_save = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let now = Instant::now();
            let done = shared.done.load(Ordering::Relaxed);
            let total = games_done + done;

            let time_up = deadline.is_some_and(|d| now >= d);
            let games_up = target_games.is_some_and(|t| total >= t);
            if time_up || games_up {
                shared.stop.store(true, Ordering::Relaxed);
                break;
            }
            if !quiet && now.duration_since(last_progress) >= progress_every {
                last_progress = now;
                let avg = shared.score_sum.load(Ordering::Relaxed) / done.max(1);
                println!(
                    "  {}",
                    color::muted(&format!(
                        "[{:>5.0}s] 累计 {} 局  本轮平均 {}  最佳 {}  2048+ {} / 8192+ {}",
                        start.elapsed().as_secs_f64(),
                        color::number(&total.to_string()),
                        color::number(&avg.to_string()),
                        color::number(&shared.best.load(Ordering::Relaxed).to_string()),
                        color::number(&shared.n2048.load(Ordering::Relaxed).to_string()),
                        color::number(&shared.n8192.load(Ordering::Relaxed).to_string())
                    ))
                );
            }
            if o.save_minutes > 0 && now.duration_since(last_save) >= save_every {
                last_save = now;
                save(&o.out, &shared.nets, total, quiet);
            }
        }
    });

    // 所有线程退出后最终存档
    let done = shared.done.load(Ordering::Relaxed);
    let total = games_done + done;
    let elapsed = start.elapsed().as_secs_f64();
    if !quiet {
        color::println_ok(&format!(
            "训练结束: 本轮 {} 局（累计 {}）/ {:.1}s = {} 局/秒",
            done,
            total,
            elapsed,
            if elapsed > 0.0 {
                (done as f64 / elapsed) as u64
            } else {
                done
            }
        ));
    }
    save(&o.out, &shared.nets, total, false);
}

fn parse_or_exit<T: std::str::FromStr>(raw: &Result<String, String>, default: T) -> T {
    match raw {
        Ok(v) => v.parse().unwrap_or(default),
        Err(e) => {
            eprintln!("{}\n\n{}", e, USAGE);
            std::process::exit(2);
        }
    }
}
