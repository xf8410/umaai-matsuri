//! D-ARC 排序 CLI 样例（阶段 1 接线演示，规格见 matsuri-darc-experiment/docs/astra/02-stage1.md）。
//!
//! 两行 fixture 对应 FlatSearch 每轮收齐的 seed 行，不是假设已有某个引擎回调。
//!
//! ```text
//! cargo run -p matsuri-cli --example darc_rank -- \
//!   --rank=darc --alpha=0.15 --lambda-max=0.6 --k-z0=2,1 --delta-median=200 --mu=8
//! ```

use matsuri_ai::darc::*;

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let mut c = Config::default();
    let mut darc = false;
    for arg in std::env::args().skip(1) {
        let (key, v) = arg.split_once('=').ok_or("expected --key=value")?;
        match key {
            "--rank" => {
                darc = match v {
                    "mean" => false,
                    "darc" => true,
                    _ => return Err("invalid rank".into()),
                }
            }
            "--alpha" => c.alpha = v.parse()?,
            "--lambda-max" => c.max = v.parse()?,
            "--delta-median" => c.delta = v.parse()?,
            "--mu" => c.mu = v.parse()?,
            "--k-z0" => {
                let (k, z) = v.split_once(',').ok_or("expected --k-z0=k,z0")?;
                c.k = k.parse()?;
                c.z0 = z.parse()?;
            }
            _ => return Err(format!("unknown flag {key}").into()),
        }
    }
    c.check()?;
    if !darc {
        c.max = 0.;
    }
    let mut batch = Batch::new(2)?;
    batch.push(91, vec![Some(100.), Some(90.)])?;
    batch.push(92, vec![Some(102.), Some(115.)])?;
    let data = batch.complete();
    let rows: Vec<_> = data.iter().map(Vec::as_slice).collect();
    println!(
        "{:?}",
        rank(
            &rows,
            c,
            State {
                z: Some(1.),
                ..State::default()
            }
        )?
    );
    Ok(())
}
