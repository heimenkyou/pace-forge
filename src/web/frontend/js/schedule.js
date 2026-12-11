/* ---------- 定时任务 ----------
 *
 * 一块面板：每个账号一行，列出计划时刻、距离、时长、随机范围，以及今天跑没跑。
 *
 * 为什么用「整表保存」而不是逐行即时生效：计划是一个整体配置，改完三个字段
 * 才是一条有效计划；逐字段 PUT 会在中间态落盘（比如时刻已改、距离还没改），
 * 万一正好到点就按半套配置跑了。所以输入只改内存，点「保存」才提交一次。
 *
 * 「立刻执行」「今天跳过」是个体动作，不经过保存——它们不该被没保存的
 * 编辑挡住。
 */
let schItems = [];
let schToday = {};
let schAccounts = [];

const SCH_STATUS = {
  done: ['ok', '已完成'],
  failed: ['err', '失败'],
  skipped: ['warn', '已跳过'],
  running: ['', '执行中'],
};

async function loadSchedules() {
  const box = $('schList');
  if (!box) return;
  try {
    const [r, acc] = await Promise.all([api('/api/schedules'), api('/api/accounts')]);
    schItems = (r.items || []).slice();
    schToday = r.today || {};
    schAccounts = (acc.accounts || []).map(a => ({
      id: a.id, uid: a.uid, label: a.label || a.name || a.username || a.id,
      loggedIn: !!a.loggedIn,
    }));
    renderSchedules(r);
  } catch (e) {
    box.innerHTML = `<div class="msg err">${esc(e.message)}</div>`;
  }
}

function schAccountName(id) {
  const a = schAccounts.find(x => x.id === id || x.uid === id);
  return a ? a.label : id;
}

function schAccountLoggedIn(id) {
  const a = schAccounts.find(x => x.id === id || x.uid === id);
  return a ? a.loggedIn : false;
}

function renderSchedules(meta) {
  const box = $('schList');
  if (!box) return;
  const cnt = $('schCount');
  if (cnt) cnt.textContent = schItems.length ? `${schItems.length} 个账号` : '未配置';

  const avail = schAccounts.filter(a => !schItems.some(s => s.uid === a.id || s.uid === a.uid));

  const rows = schItems.map((s, i) => {
    const rec = schToday[s.uid];
    const [cls, label] = rec ? (SCH_STATUS[rec.status] || ['', rec.status]) : ['', '今日未跑'];
    const when = rec && rec.at_ms
      ? new Date(rec.at_ms).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' })
      : '';
    const reason = rec && rec.reason ? `<span class="sch-reason" title="${esc(rec.reason)}">${esc(rec.reason)}</span>` : '';
    const live = schAccountLoggedIn(s.uid);
    return `<div class="sch-row" data-i="${i}">
      <div class="sch-name">
        <b title="${esc(s.uid)}">${esc(schAccountName(s.uid))}</b>
        ${live ? '' : '<span class="tag warn">未登录</span>'}
      </div>
      <div class="sch-fields"><input type="time" data-f="time_of_day" value="${esc(s.time_of_day)}" aria-label="计划时刻"></div>
      <div class="sch-fields"><input type="number" data-f="distance_km" step="0.25" min="0.1" max="42" value="${s.distance_km}" aria-label="距离公里"></div>
      <div class="sch-fields"><input type="number" data-f="duration_min" step="1" min="1" max="120" value="${s.duration_min}" aria-label="时长分钟"></div>
      <div class="sch-fields"><input type="number" data-f="jitter_min" step="5" min="0" max="120" value="${s.jitter_min}" aria-label="随机偏移分钟"></div>
      <div>
        <span class="sch-state ${cls}">${esc(label)}${when ? ' ' + when : ''}</span>
        ${reason}
        <label class="sch-on"><input type="checkbox" data-f="enabled" ${s.enabled ? 'checked' : ''}> 启用</label>
      </div>
      <div class="sch-acts">
        <button class="ghost mini" data-act="run" data-i="${i}">执行</button>
        <button class="ghost mini" data-act="skip" data-i="${i}">跳过</button>
        <button class="ghost mini" data-act="del" data-i="${i}">删除</button>
      </div>
    </div>`;
  }).join('');

  const head = schItems.length
    ? `<div class="sch-head"><span>账号</span><span>时刻</span><span>距离 km</span>
         <span>时长 min</span><span>随机 ±min</span><span>今日</span><span></span></div>`
    : '';

  const add = avail.length
    ? `<div class="runform"><select id="schAddSel" aria-label="选择要加计划的账号">
         ${avail.map(a => `<option value="${esc(a.id)}">${esc(a.label)}</option>`).join('')}
       </select><button class="ghost" id="schAdd">加计划</button></div>`
    : '';

  const hint = meta
    ? `<p class="hint">计划时刻按服务器本地时区；「随机」是每天在此范围内取一个固定偏移，
       避免天天同一秒提交。超过计划时刻 ${meta.graceMin} 分钟仍未执行就不再补跑。
       距离与时长是提交参数，和「刷跑」面板各自独立。</p>`
    : '';

  box.innerHTML = `<div class="sch-table">${head}${rows}</div>` +
    (rows ? '' : '<div class="empty">还没有定时计划。选一个账号加进来。</div>') +
    add +
    `<div class="runform sch-save"><button id="schSave">保存计划</button>
       <span class="hint">改完字段点保存才生效</span></div>` +
    hint +
    '<div id="schMsg" class="msg"></div>';
}

/// 从界面读回一条计划（保留 uid 与未在表单里暴露的字段）。
function readScheduleRow(el) {
  const i = Number(el.dataset.i);
  const s = { ...schItems[i] };
  el.querySelectorAll('[data-f]').forEach(inp => {
    const f = inp.dataset.f;
    if (f === 'enabled') s.enabled = inp.checked;
    else if (f === 'time_of_day') s.time_of_day = inp.value;
    else s[f] = Number(inp.value);
  });
  schItems[i] = s;
  return s;
}

/// 把界面上的编辑回读进 `schItems`。
function syncSchedulesFromDom() {
  document.querySelectorAll('#schList .sch-row').forEach(el => readScheduleRow(el));
}

/// 只提交，不回读。
///
/// 必须和「回读」分开：删除时数组已经少了一条，若再按 DOM 的 `data-i`
/// 回读，最后一行的下标就越界了（`{...undefined}` → `{}`），提交上去是
/// `missing field 'uid'`；删中间那行更糟，后面每一行都会错位写进别人的计划。
async function putSchedules() {
  const msg = $('schMsg');
  try {
    const r = await api('/api/schedules', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ items: schItems }),
    });
    schItems = (r.items || []).slice();
    schToday = r.today || {};
    renderSchedules(r);
    const m = $('schMsg');
    if (m) m.innerHTML = '<span class="ok">已保存</span>';
  } catch (e) {
    if (msg) msg.innerHTML = `<span class="err">${esc(e.message)}</span>`;
  }
}

async function saveSchedules() {
  syncSchedulesFromDom();
  return putSchedules();
}

/// 所有按钮都走 document 级委托。
///
/// 这些按钮是 `renderSchedules` 生成后塞进 DOM 的，脚本加载那一刻还不存在；
/// 直接 `$('id').addEventListener` 只会绑到一个 null，点了没反应。
document.addEventListener('click', async ev => {
  const addBtn = ev.target.closest('#schAdd');
  if (addBtn) {
    syncSchedulesFromDom();
    const sel = $('schAddSel');
    const id = sel && sel.value;
    if (!id) return;
    schItems.push({
      uid: id, enabled: true, time_of_day: '07:20', jitter_min: 15,
      distance_km: 4.25, duration_min: 24, run_mode: 1, sport_type: 1,
    });
    renderSchedules();
    return;
  }

  const btn = ev.target.closest('#schSave, [data-act]');
  if (!btn) return;
  if (btn.id === 'schSave') return saveSchedules();

  const act = btn.dataset.act;
  const i = Number(btn.dataset.i);
  const s = schItems[i];
  if (!s) return;
  const msg = $('schMsg');

  if (act === 'del') {
    if (!confirm(`删除 ${schAccountName(s.uid)} 的定时计划？今天已跑的不受影响。`)) return;
    const uid = s.uid;
    // 先回读（保住刚改的字段），再按 uid 过滤——不要用下标：
    // 数组一删，界面上每一行的 data-i 都还是旧值。
    syncSchedulesFromDom();
    schItems = schItems.filter(x => x.uid !== uid);
    return putSchedules();
  }

  btn.disabled = true;
  try {
    const r = await api(`/api/schedules/${encodeURIComponent(s.uid)}/${act === 'run' ? 'run-now' : 'skip'}`, { method: 'POST' });
    if (act === 'run') {
      const label = r.status === 'done' ? '已提交' : '未提交';
      const extra = r.recordId ? `（rrid ${r.recordId}）` : '';
      await loadSchedules();
      const m = $('schMsg');
      if (m) m.innerHTML = `<span class="${r.status === 'done' ? 'ok' : 'err'}">${esc(label + extra + (r.reason ? '：' + r.reason : ''))}</span>`;
    } else {
      await loadSchedules();
    }
  } catch (e) {
    if (msg) msg.innerHTML = `<span class="err">${esc(e.message)}</span>`;
  } finally {
    btn.disabled = false;
  }
});

$('schedulePanel')?.addEventListener('toggle', ev => {
  if (ev.target.open) loadSchedules();
});