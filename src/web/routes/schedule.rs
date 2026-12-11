//! 定时任务的 HTTP 接口。
//!
//! 四个动作：看现状、整体替换计划、立刻跑一次、今天跳过。
//! 具体的调度与执行在 [`crate::web::schedule`]。

use serde_json::{Value, json};
use tiny_http::Request;

use crate::error::Error;
use crate::web::http::{json_err, json_ok};
use crate::web::schedule::{self, Schedule};
use crate::web::state::Shared;

/// `GET /api/schedules` —— 计划 + 今天各账号的结果。
pub(crate) fn handle_schedule_list(request: Request) -> Result<(), Error> {
    json_ok(request, schedule::snapshot())
}

/// `PUT /api/schedules` —— 整体替换。
///
/// 用整体替换而不是逐条增删：前端就是一个表单，一次提交全部；
/// 逐条接口反而要处理「中途失败留了半套配置」。
pub(crate) fn handle_schedule_put(request: Request, body: &Value) -> Result<(), Error> {
    let raw = body.get("items").cloned().unwrap_or(Value::Null);
    let items: Vec<Schedule> = match serde_json::from_value(raw) {
        Ok(v) => v,
        Err(e) => return json_err(request, &format!("计划格式不对：{e}")),
    };
    match schedule::replace(items) {
        Ok(()) => json_ok(request, schedule::snapshot()),
        Err(msg) => json_err(request, &msg),
    }
}

/// `POST /api/schedules/{uid}/run-now` —— 立刻跑一次（不等到点）。
///
/// 走与定时完全相同的执行链路，所以同样会检查登录态与「今日已提交」。
pub(crate) fn handle_schedule_run_now(
    request: Request,
    state: &Shared,
    uid: &str,
) -> Result<(), Error> {
    match schedule::run_now(state, uid) {
        Ok(v) => json_ok(request, v),
        Err(msg) => json_err(request, &msg),
    }
}

/// `POST /api/schedules/{uid}/skip` —— 今天不再自动跑。
pub(crate) fn handle_schedule_skip(request: Request, uid: &str) -> Result<(), Error> {
    if schedule::skip_today(uid) {
        json_ok(request, json!({"uid": uid, "skipped": true}))
    } else {
        json_err(request, "这个账号还没有定时计划")
    }
}
