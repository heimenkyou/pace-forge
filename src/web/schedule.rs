//! 内置定时任务。
//!
//! 每个账号一条计划：几点跑、跑多远、跑多久。到点由 web 进程自己触发，
//! 不再依赖外部 crontab。
//!
//! ## 两条容易踩的设计点
//!
//! **抖动按「当天」稳定**。同一账号每天的计划时刻会加一个随机偏移，避免
//! 天天同一秒提交。偏移由 `hash(账号 + 日期)` 算出，**同一天恒定**——如果
//! 每次 tick 重新随机，宽限窗口内会反复判定「到点了」。
//!
//! **执行前临时切 `current`，跑完还原**。提交链路读的是 `state.current`
//! 指向的 client，所以定时跑别的账号必须切过去。切换与提交之间用一把全局
//! 运行锁串起来，避免和网页上的手动提交交叉——两条路径同时改 `current`
//! 会让记录落到别人的账号下（那个坑以前踩过，见 `handle_run` 的 expectUid）。

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::state::{Shared, lock_state};

/// 扫描间隔（秒）。最细的粒度就是一分钟，半分钟扫一次足够。
const TICK_SEC: u64 = 30;

/// 超过计划时刻多久就不再补跑（分钟）。
///
/// 设太大，服务重启后会把当天错过的全补一遍；设太小，机器睡过一轮就漏了。
/// 90 分钟能覆盖常见的中断，又不至于晚上十点还在跑早上的任务。
const GRACE_MIN: i64 = 90;

/// 状态文件只保留最近多少天。
const KEEP_DAYS: usize = 14;

/// 全局运行锁：定时任务与手动提交互斥。
static RUN_LOCK: Mutex<()> = Mutex::new(());

/// 拿运行锁。调用方持锁期间才会碰 `state.current` 并提交。
///
/// 锁中毒时直接恢复继续——这里保护的是「别交叉执行」，不是数据完整性，
/// 上一个持锁线程 panic 不该让之后的每一次提交都失败。
pub(super) fn run_guard() -> MutexGuard<'static, ()> {
    RUN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn d_true() -> bool {
    true
}

fn d_version() -> u32 {
    1
}

fn d_run_mode() -> i64 {
    1
}

fn d_sport() -> i64 {
    1
}

/// 一个账号的计划。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct Schedule {
    /// 账号 id（登录后就是 uid）。
    pub uid: String,
    #[serde(default = "d_true")]
    pub enabled: bool,
    /// 计划时刻，`HH:MM`（服务器本地时区）。
    pub time_of_day: String,
    /// 当日随机偏移上限（分钟），0 表示不偏移。
    #[serde(default)]
    pub jitter_min: i64,
    /// 生效起始日 `YYYY-MM-DD`；空表示不限制。
    #[serde(default)]
    pub start_date: String,
    /// 生效截止日 `YYYY-MM-DD`（含当天）；空表示不限制。
    #[serde(default)]
    pub end_date: String,
    /// 学期目标里程（公里）；0 表示不按目标停。
    #[serde(default)]
    pub target_km: f64,
    pub distance_km: f64,
    pub duration_min: f64,
    #[serde(default = "d_run_mode")]
    pub run_mode: i64,
    #[serde(default = "d_sport")]
    pub sport_type: i64,
}

impl Schedule {
    /// 计划时刻的分钟数；格式不合法返回 `None`。
    fn base_minutes(&self) -> Option<i64> {
        let (h, m) = self.time_of_day.split_once(':')?;
        let h: i64 = h.trim().parse().ok()?;
        let m: i64 = m.trim().parse().ok()?;
        (0..=23).contains(&h).then_some(())?;
        (0..=59).contains(&m).then_some(())?;
        Some(h * 60 + m)
    }

    /// 今天是否落在生效区间内。两个日期都空表示不限。
    ///
    /// 用字符串比较即可：`YYYY-MM-DD` 字典序与日期序一致。
    fn active_on(&self, day: &str) -> bool {
        if !self.start_date.is_empty() && day < self.start_date.as_str() {
            return false;
        }
        if !self.end_date.is_empty() && day > self.end_date.as_str() {
            return false;
        }
        true
    }

    /// 当天实际执行的分钟数（含稳定偏移）。
    fn target_minutes(&self, day: &str) -> Option<i64> {
        let base = self.base_minutes()?;
        let off = stable_offset(&self.uid, day, self.jitter_min);
        Some((base + off).clamp(0, 24 * 60 - 1))
    }
}

/// `YYYY-MM-DD` 的粗校验：位数、分隔符、月日范围。
fn is_day(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let part = |range: std::ops::Range<usize>| -> Option<u32> {
        let seg = &text[range];
        if seg.bytes().all(|c| c.is_ascii_digit()) {
            seg.parse().ok()
        } else {
            None
        }
    };
    matches!(
        (part(0..4), part(5..7), part(8..10)),
        (Some(year), Some(month), Some(day))
            if year >= 2000 && (1..=12).contains(&month) && (1..=31).contains(&day)
    )
}

/// 学期有效里程是否已达目标。`target_km <= 0` 表示不按目标停。
fn reached_target(valid_m: f64, target_km: f64) -> bool {
    target_km > 0.0 && valid_m >= target_km * 1000.0
}

/// 同一账号同一天恒定、不同天不同的偏移。
///
/// FNV-1a：够散、无依赖、结果可复现（同样的账号与日期永远同一个值）。
fn stable_offset(uid: &str, day: &str, jitter_min: i64) -> i64 {
    if jitter_min <= 0 {
        return 0;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in uid.bytes().chain(day.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    let span = u64::from(u32::try_from(jitter_min * 2 + 1).unwrap_or(1));
    #[allow(
        clippy::cast_possible_wrap,
        reason = "取模结果小于 2×90，远在 i64 范围内"
    )]
    {
        (h % span) as i64 - jitter_min
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(super) struct ScheduleFile {
    #[serde(default = "d_version")]
    pub version: u32,
    #[serde(default)]
    pub items: Vec<Schedule>,
}

/// 某账号某天的执行结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RunRecord {
    /// `running` / `done` / `failed` / `skipped`
    pub status: String,
    pub at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rrid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(super) struct ScheduleState {
    /// 日期 → 账号 → 结果
    #[serde(default)]
    pub days: std::collections::BTreeMap<String, std::collections::BTreeMap<String, RunRecord>>,
}

impl ScheduleState {
    fn get(&self, day: &str, uid: &str) -> Option<&RunRecord> {
        self.days.get(day).and_then(|m| m.get(uid))
    }

    fn put(&mut self, day: &str, uid: &str, rec: RunRecord) {
        self.days
            .entry(day.to_string())
            .or_default()
            .insert(uid.to_string(), rec);
        self.trim();
    }

    /// 只留最近 [`KEEP_DAYS`] 天，避免文件无限长。
    fn trim(&mut self) {
        while self.days.len() > KEEP_DAYS {
            let oldest = self.days.keys().next().cloned();
            match oldest {
                Some(k) => {
                    self.days.remove(&k);
                }
                None => break,
            }
        }
    }
}

/// 内存里的唯一副本。调度线程与 HTTP 处理共用。
static STORE: Mutex<Option<Store>> = Mutex::new(None);

#[derive(Debug, Default)]
struct Store {
    file: ScheduleFile,
    state: ScheduleState,
}

fn sched_path() -> std::path::PathBuf {
    crate::api::session::data_dir().join("schedules.json")
}

fn state_path() -> std::path::PathBuf {
    crate::api::session::data_dir().join("schedule-state.json")
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(p: &std::path::Path) -> T {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_json<T: Serialize>(p: &std::path::Path, v: &T) {
    let Ok(text) = serde_json::to_string_pretty(v) else {
        return;
    };
    // 复用 session 的落盘原语：建目录 + 0600，不自己造一套权限处理。
    if let Some(dir) = p.parent() {
        let _ = crate::api::session::ensure_dir(dir);
    }
    let _ = crate::api::session::write_file_private(p, text.as_bytes());
}

impl Store {
    fn load() -> Self {
        Self {
            file: read_json(&sched_path()),
            state: read_json(&state_path()),
        }
    }

    fn save_file(&self) {
        write_json(&sched_path(), &self.file);
    }

    fn save_state(&self) {
        write_json(&state_path(), &self.state);
    }
}

/// 对 STORE 做一次读改写。锁中毒时恢复继续（见 `run_guard` 的说明）。
fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut g = STORE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if g.is_none() {
        *g = Some(Store::load());
    }
    #[allow(clippy::unwrap_used, reason = "上一行刚保证不是 None")]
    f(g.as_mut().unwrap())
}

/// 本地时区的「分钟数（自零点起）」。
fn local_minutes(ms: i64) -> i64 {
    let local = ms / 1000 + crate::api::obs::tz_offset_sec();
    local.rem_euclid(86_400) / 60
}

fn today(ms: i64) -> String {
    crate::api::flow::day_key_of(ms)
}

/// 给前端/接口看的一份快照。
pub(super) fn snapshot() -> Value {
    with_store(|s| {
        let now = crate::crypto::envelope::now_ms();
        let day = today(now);
        let today_map = s.state.days.get(&day).cloned().unwrap_or_default();
        // 条目的「阶段」由日期算出来，不落盘：改了日期立刻反映。
        let phases: serde_json::Map<String, Value> = s
            .file
            .items
            .iter()
            .map(|it| {
                let p = if !it.start_date.is_empty() && day < it.start_date {
                    "未开始"
                } else if !it.end_date.is_empty() && day > it.end_date {
                    "已结束"
                } else {
                    "进行中"
                };
                (it.uid.clone(), Value::String(p.into()))
            })
            .collect();
        json!({
            "items": s.file.items,
            "today": today_map,
            "phase": phases,
            "day": day,
            "nowMinutes": local_minutes(now),
            "graceMin": GRACE_MIN,
        })
    })
}

/// 整体替换计划列表。校验失败的条目直接拒，不做部分写入。
pub(super) fn replace(items: Vec<Schedule>) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for it in &items {
        if it.uid.trim().is_empty() {
            return Err("uid 不能为空".into());
        }
        if !seen.insert(it.uid.clone()) {
            return Err(format!("账号 {} 出现了两次", it.uid));
        }
        if it.base_minutes().is_none() {
            return Err(format!("时刻格式不对（要 HH:MM）：{}", it.time_of_day));
        }
        if !(0.0..=42.0).contains(&it.distance_km) || it.distance_km <= 0.0 {
            return Err(format!("距离需在 0~42 公里之间：{}", it.distance_km));
        }
        if !(0.0..=120.0).contains(&it.duration_min) || it.duration_min <= 0.0 {
            return Err(format!("时长需在 0~120 分钟之间：{}", it.duration_min));
        }
        if !(0..=120).contains(&it.jitter_min) {
            return Err(format!("随机范围需在 0~120 分钟之间：{}", it.jitter_min));
        }
        for (name, v) in [("起始日", &it.start_date), ("截止日", &it.end_date)] {
            if !v.is_empty() && !is_day(v) {
                return Err(format!("{name}格式不对（要 YYYY-MM-DD）：{v}"));
            }
        }
        if !it.start_date.is_empty() && !it.end_date.is_empty() && it.start_date > it.end_date {
            return Err("起始日晚于截止日".into());
        }
        if !(0.0..=500.0).contains(&it.target_km) {
            return Err(format!("目标里程需在 0~500 公里之间：{}", it.target_km));
        }
    }
    with_store(|s| {
        s.file.items = items;
        s.file.version = 1;
        s.save_file();
    });
    Ok(())
}

/// 手动触发一次，不等计划时刻。
///
/// 与定时路径共用 `execute`，但跳过「今日已提交过」的前置判断——用户点了
/// 「立刻执行」就是明确要求跑一次。600 秒静默窗口由提交流程自己把关。
pub(super) fn run_now(state: &Shared, uid: &str) -> Result<Value, String> {
    let sch = with_store(|s| s.file.items.iter().find(|i| i.uid == uid).cloned());
    let Some(sch) = sch else {
        return Err("这个账号还没有定时计划".into());
    };
    let now = crate::crypto::envelope::now_ms();
    let day = today(now);
    let rec = execute_inner(state, &sch, &day, true);
    with_store(|s| {
        s.state.put(&day, uid, rec.clone());
        s.save_state();
    });
    Ok(json!({
        "uid": uid,
        "status": rec.status,
        "recordId": rec.rrid,
        "reason": rec.reason,
    }))
}

/// 手动标记今天跳过（不再自动跑）。
pub(super) fn skip_today(uid: &str) -> bool {
    let now = crate::crypto::envelope::now_ms();
    let day = today(now);
    with_store(|s| {
        if !s.file.items.iter().any(|i| i.uid == uid) {
            return false;
        }
        s.state.put(
            &day,
            uid,
            RunRecord {
                status: "skipped".into(),
                at_ms: now,
                rrid: None,
                reason: Some("手动跳过".into()),
            },
        );
        s.save_state();
        true
    })
}

/// 起调度线程。服务启动时调用一次。
pub(super) fn spawn(state: Shared) {
    std::thread::spawn(move || {
        // 首次 tick 前先落一次盘，把默认空文件建出来，
        // 让人能直接编辑 `schedules.json` 而不必先打开网页。
        with_store(|s| {
            if !sched_path().exists() {
                s.save_file();
            }
        });
        loop {
            std::thread::sleep(Duration::from_secs(TICK_SEC));
            let guard = std::panic::AssertUnwindSafe(|| tick(&state));
            if std::panic::catch_unwind(guard).is_err() {
                eprintln!("! [sched] 本轮扫描 panic（已隔离，线程继续）");
            }
        }
    });
}

/// 扫一轮：把到点的账号跑掉。
fn tick(state: &Shared) {
    let now = crate::crypto::envelope::now_ms();
    let day = today(now);
    let minutes = local_minutes(now);

    // 先把「该跑谁」算出来，再逐个执行——执行期间会拿运行锁，不能在持锁时
    // 还握着 STORE（两把锁的顺序反了会死锁）。
    let due: Vec<Schedule> = with_store(|s| {
        s.file
            .items
            .iter()
            .filter(|it| it.enabled)
            .filter(|it| {
                // 生效区间外整条计划不参与今天的挑选（配置留着，到期自动恢复）。
                if !it.active_on(&day) {
                    return false;
                }
                let Some(target) = it.target_minutes(&day) else {
                    return false;
                };
                if minutes < target || minutes > target + GRACE_MIN {
                    return false;
                }
                // 已经跑过、失败过、主动跳过：今天都不再动
                s.state.get(&day, &it.uid).is_none()
            })
            .cloned()
            .collect()
    });

    for sch in due {
        run_scheduled(state, &sch, &day);
    }
}

/// 执行一条计划并记录结果。
fn run_scheduled(state: &Shared, sch: &Schedule, day: &str) {
    // 先占位成 running，避免同一天被 tick 重复挑中。
    with_store(|s| {
        s.state.put(
            day,
            &sch.uid,
            RunRecord {
                status: "running".into(),
                at_ms: crate::crypto::envelope::now_ms(),
                rrid: None,
                reason: None,
            },
        );
        s.save_state();
    });

    let rec = execute(state, sch, day, false);

    with_store(|s| {
        s.state.put(day, &sch.uid, rec.clone());
        s.save_state();
    });
    println!(
        "[sched] {} → {}{}",
        sch.uid,
        rec.status,
        rec.reason.map(|r| format!("（{r}）")).unwrap_or_default()
    );
}

/// 定时路径：跳过「今日已提交」时按失败之外的语义记为 skipped。
fn execute(state: &Shared, sch: &Schedule, day: &str, force: bool) -> RunRecord {
    execute_inner(state, sch, day, force)
}

/// 真正跑一次。切账号 → 提交 → 还原。
fn execute_inner(state: &Shared, sch: &Schedule, day: &str, force: bool) -> RunRecord {
    let now = crate::crypto::envelope::now_ms();
    let fail = |msg: String| RunRecord {
        status: "failed".into(),
        at_ms: now,
        rrid: None,
        reason: Some(msg),
    };

    // 锁住整段：切 current 与提交必须原子于其它提交。
    let _guard = run_guard();

    let prev_current;
    {
        let mut st = lock_state(state);
        let Some(acc) = st.book.get(&sch.uid) else {
            return fail("账号不存在".into());
        };
        if !acc.logged_in() {
            return fail("登录态失效，需要重登".into());
        }
        // 今天已经提交过（不管是定时还是手动）就不再跑；手动触发时不拦。
        if !force && acc.last_submit_ms > 0 && today(acc.last_submit_ms) == day {
            return RunRecord {
                status: "skipped".into(),
                at_ms: now,
                rrid: None,
                reason: Some("今日已提交过".into()),
            };
        }
        prev_current = st.current.clone();
        st.current = Some(sch.uid.clone());
    }

    // 达标即停：查一次本学期有效里程，够了就不再跑。
    // 只在定时路径生效——手动「立刻执行」是明确要求再跑一次。
    if !force && sch.target_km > 0.0 {
        let client = lock_state(state).client().cloned();
        let reached = client
            .and_then(|c| crate::api::semester::fetch_summary(&c).ok())
            .is_some_and(|sm| reached_target(sm.semester_valid_dis, sch.target_km));
        if reached {
            let mut st = lock_state(state);
            st.current = prev_current;
            return RunRecord {
                status: "skipped".into(),
                at_ms: now,
                rrid: None,
                reason: Some("已达到目标里程".into()),
            };
        }
    }

    let body = json!({
        "distance": sch.distance_km,
        "duration": sch.duration_min,
        "runMode": sch.run_mode,
        "sportType": sch.sport_type,
        "expectUid": sch.uid,
    });
    let form = crate::web::dto::run::PlanForm::parse(&body);
    let out = crate::web::routes::run::run_once(state, &form);

    // 无论成败都还原，否则网页上的「当前账号」会被定时任务改掉。
    {
        let mut st = lock_state(state);
        st.current = prev_current;
    }

    match out {
        Ok(v) => {
            let rrid = v.get("recordId").and_then(Value::as_i64);
            let submitted = v.get("submitted").and_then(Value::as_bool).unwrap_or(false);
            if submitted {
                RunRecord {
                    status: "done".into(),
                    at_ms: crate::crypto::envelope::now_ms(),
                    rrid,
                    reason: None,
                }
            } else {
                RunRecord {
                    status: "failed".into(),
                    at_ms: crate::crypto::envelope::now_ms(),
                    rrid,
                    reason: Some("未提交（仅生成）".into()),
                }
            }
        }
        Err(e) => fail(format!("{e:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{GRACE_MIN, Schedule, is_day, reached_target, stable_offset};

    fn sch(uid: &str, time: &str, jitter: i64) -> Schedule {
        Schedule {
            uid: uid.into(),
            enabled: true,
            time_of_day: time.into(),
            jitter_min: jitter,
            start_date: String::new(),
            end_date: String::new(),
            target_km: 0.0,
            distance_km: 4.0,
            duration_min: 24.0,
            run_mode: 1,
            sport_type: 1,
        }
    }

    fn with_range(mut s: Schedule, start: &str, end: &str) -> Schedule {
        s.start_date = start.into();
        s.end_date = end.into();
        s
    }

    /// 时刻解析：合法值能转成分钟数，越界与乱写返回 None。
    #[test]
    fn base_minutes_validates() {
        assert_eq!(sch("a", "07:20", 0).base_minutes(), Some(440));
        assert_eq!(sch("a", "00:00", 0).base_minutes(), Some(0));
        assert_eq!(sch("a", "23:59", 0).base_minutes(), Some(1439));
        assert_eq!(sch("a", "24:00", 0).base_minutes(), None);
        assert_eq!(sch("a", "07:60", 0).base_minutes(), None);
        assert_eq!(sch("a", "720", 0).base_minutes(), None);
        assert_eq!(sch("a", "", 0).base_minutes(), None);
    }

    /// 抖动必须「同账号同一天恒定」——否则宽限窗口内会反复触发。
    #[test]
    fn jitter_is_stable_within_a_day() {
        let a = stable_offset("10111826", "2026-12-12", 30);
        let b = stable_offset("10111826", "2026-12-12", 30);
        assert_eq!(a, b, "同一天的偏移必须恒定");
        assert!((-30..=30).contains(&a), "偏移要落在 ±jitter 内：{a}");
    }

    /// 换一天或换账号应当换一个值（不强求每次不同，但不会全同）。
    #[test]
    fn jitter_varies_across_days_and_accounts() {
        let base = stable_offset("10111826", "2026-12-12", 30);
        let days: Vec<i64> = (0..10)
            .map(|i| stable_offset("10111826", &format!("2026-12-{i:02}"), 30))
            .collect();
        assert!(
            days.iter().any(|&v| v != base),
            "不同日期的偏移不该完全一致"
        );
        let users: Vec<i64> = (0..10)
            .map(|i| stable_offset(&format!("u{i}"), "2026-12-12", 30))
            .collect();
        assert!(
            users.iter().any(|&v| v != base),
            "不同账号的偏移不该完全一致"
        );
    }

    /// jitter=0 时不偏移；偏移后仍落在 0..1440 内。
    #[test]
    fn target_minutes_clamps_into_a_day() {
        assert_eq!(stable_offset("a", "d", 0), 0);
        assert_eq!(sch("a", "07:20", 0).target_minutes("d"), Some(440));
        // 00:10 加负偏移会被夹到 0，不会变成昨天的时刻
        let t = sch("a", "00:10", 120).target_minutes("d").unwrap();
        assert!((0..24 * 60).contains(&t), "跨日要夹回当天：{t}");
        let t2 = sch("a", "23:50", 120).target_minutes("d").unwrap();
        assert!((0..24 * 60).contains(&t2), "跨日要夹回当天：{t2}");
    }

    /// 宽限窗口必须是正数，否则「到点」永远不成立。
    ///
    /// 用 const 断言：这是编译期就该成立的事，跑测试才有意义太晚。
    const _: () = assert!(GRACE_MIN > 0);

    /// 生效区间：两端都含边界，空值表示不限。
    #[test]
    fn active_window_includes_both_ends() {
        let s = with_range(sch("a", "07:20", 0), "2026-12-01", "2026-12-31");
        assert!(s.active_on("2026-12-01"), "起始日当天要算生效");
        assert!(s.active_on("2026-12-15"));
        assert!(s.active_on("2026-12-31"), "截止日当天要算生效");
        assert!(!s.active_on("2026-11-30"), "起始日前不生效");
        assert!(!s.active_on("2027-01-01"), "截止日后已结束");
    }

    /// 任一为空就不限；两个都空 = 永久。
    #[test]
    fn active_window_opens_ended_or_unbounded() {
        let open = with_range(sch("a", "07:20", 0), "", "");
        assert!(open.active_on("1999-01-01") && open.active_on("2099-12-31"));
        let from = with_range(sch("a", "07:20", 0), "2026-12-01", "");
        assert!(!from.active_on("2026-11-30") && from.active_on("2099-12-31"));
        let until = with_range(sch("a", "07:20", 0), "", "2026-12-31");
        assert!(until.active_on("1999-01-01") && !until.active_on("2027-01-01"));
    }

    /// 达标判定：目标为 0 表示不停；刚好等于目标也算达标。
    #[test]
    fn target_stops_only_when_positive_and_reached() {
        assert!(!reached_target(99_000.0, 0.0), "没设目标就不该停");
        assert!(reached_target(48_000.0, 48.0), "刚好达标要停");
        assert!(reached_target(49_000.0, 48.0));
        assert!(!reached_target(47_999.0, 48.0), "差一米不算达标");
    }

    /// 日期格式校验：合法值通过，越界与乱写不通过。
    #[test]
    fn is_day_checks_format() {
        assert!(is_day("2026-12-11"));
        assert!(is_day("2026-01-01"));
        assert!(!is_day("2026-1-1"), "位数不够");
        assert!(!is_day("2026/12/11"), "分隔符不对");
        assert!(!is_day("2026-13-01"), "月份越界");
        assert!(!is_day("2026-12-32"), "日期越界");
        assert!(!is_day(""), "空串不通过（空值由调用方另行放过）");
    }
}
