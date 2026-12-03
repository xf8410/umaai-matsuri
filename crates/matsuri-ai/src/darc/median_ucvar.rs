//! Median-Anchored UCVaR：λ 门控、统计口径与目标函数（D-ARC 阶段 1 纯函数）。
//!
//! 规格：`matsuri-darc-experiment/docs/astra/02-stage1.md`（逐行对齐）。
//! `λ=0` 严格等价原始均值排序；中位数惩罚只在 `λ>0` 分支生效。

use super::Result;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub alpha: f64,
    pub max: f64,
    pub k: f64,
    pub z0: f64,
    pub delta: f64,
    pub mu: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            alpha: 0.15,
            max: 0.6,
            k: 2.,
            z0: 1.,
            delta: 200.,
            mu: 8.,
        }
    }
}

impl Config {
    pub fn check(self) -> Result<()> {
        if ![self.alpha, self.max, self.k, self.z0, self.delta, self.mu]
            .iter()
            .all(|v| v.is_finite())
            || !(0. < self.alpha && self.alpha <= 1.)
            || !(0.0..=1.).contains(&self.max)
            || self.k <= 0.
            || self.delta < 0.
            || self.mu < 0.
        {
            Err("invalid D-ARC config")
        } else {
            Ok(())
        }
    }
}

/// checkpoint = (remaining usable turns, sum of missing levels); races = (eligible turns, owed races).
#[derive(Clone, Copy, Default)]
pub struct State {
    pub z: Option<f64>,
    pub checkpoint: Option<(u16, u16)>,
    pub races: Option<(u16, u16)>,
    pub ill: bool,
}

/// 动态 λ：z 必须来自同分制的 `(Vref−turn_mean)/turn_sd`；缺标准差/非正/首回合无基线传 `None`。
pub fn lambda(c: Config, s: State) -> Result<f64> {
    c.check()?;
    let Some(z) = s.z.filter(|v| v.is_finite()) else {
        return Ok(0.);
    };
    let tight = |p: Option<(u16, u16)>| {
        p.is_some_and(|(turns, need)| need > 0 && turns <= need.saturating_add(1))
    };
    if s.ill || tight(s.checkpoint) || tight(s.races) {
        return Ok(0.);
    }
    let x = c.k * (z - c.z0);
    let e = (-x.abs()).exp();
    Ok(c.max * if x >= 0. { 1. / (1. + e) } else { e / (1. + e) })
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub mean: f64,
    pub median: f64,
    pub tail: f64,
}

/// 线性插值阈值 `Q(1−α)`；`score >= Q` 全纳入（并列全算）；`Nα < 2` 退化为均值。
pub fn stats(mut x: Vec<f64>, alpha: f64) -> Result<Stats> {
    if x.is_empty()
        || !(0. < alpha && alpha <= 1.)
        || x.iter().any(|v| !v.is_finite() || v.abs() > 1e12)
    {
        return Err("invalid terminal scores or alpha");
    }
    x.sort_by(f64::total_cmp);
    let n = x.len();
    let mean = x.iter().sum::<f64>() / n as f64;
    let median = (x[(n - 1) / 2] + x[n / 2]) * 0.5;
    let h = (n - 1) as f64 * (1. - alpha);
    let i = h.floor() as usize;
    let q = x[i] + (x[(i + 1).min(n - 1)] - x[i]) * h.fract();
    let t = &x[x.partition_point(|v| *v < q)..];
    let tail = if (n as f64) * alpha < 2. || t.len() < 2 {
        mean
    } else {
        t.iter().sum::<f64>() / t.len() as f64
    };
    Ok(Stats { mean, median, tail })
}

/// 目标：`λ=0` 严格均值；`λ>0` 为 `(1-λ)mean + λtail − μ·max(best−median−δ, 0)`。
pub fn objective(s: Stats, best: f64, c: Config, l: f64) -> f64 {
    if l == 0. {
        s.mean
    } else {
        (1. - l) * s.mean + l * s.tail - c.mu * (best - s.median - c.delta).max(0.)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral() {
        let c = Config::default();
        let a = stats(vec![0., 0., 900.], 0.2).unwrap();
        assert_eq!(objective(a, 250., c, 0.), 300.);
        assert!(objective(a, 250., c, 0.) > 250.);
    }

    #[test]
    fn guard() {
        let a = Stats {
            mean: 100.,
            median: 100.,
            tail: 500.,
        };
        assert_eq!(objective(a, 400., Config::default(), 0.5), -500.);
    }

    #[test]
    fn singleton() {
        let mut x = vec![0.; 9];
        x.push(1000.);
        assert_eq!(stats(x, 0.1).unwrap().tail, 100.);
    }

    #[test]
    fn tiny() {
        assert_eq!(stats(vec![2., 4., 9.], 0.1).unwrap().tail, 5.);
    }

    #[test]
    fn missing() {
        assert_eq!(lambda(Config::default(), State::default()).unwrap(), 0.);
    }

    #[test]
    fn safety() {
        let s = State {
            z: Some(1000.),
            races: Some((3, 2)),
            ..State::default()
        };
        assert_eq!(lambda(Config::default(), s).unwrap(), 0.);
    }

    #[test]
    fn ties() {
        assert_eq!(stats(vec![0., 8., 8., 12.], 0.5).unwrap().tail, 28. / 3.);
    }
}
