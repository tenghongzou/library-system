const $ = id => document.getElementById(id), f = $('f');
const act = () => f.elements.act.value;
const icon = n => document.querySelector(`#icons [data-i="${n}"]`).firstElementChild.cloneNode(true);
const el = (tag, text, cls) => { const e = document.createElement(tag); e.textContent = text; if (cls) e.className = cls; return e; };

// 目前的讀者。每次借書都用這裡的證號，畫面上一定同時顯示姓名
let who = null, loading = null, idle;
const show = p => {
  who = p;
  $('who').hidden = !p; $('cardrow').hidden = !!p || act() !== 'checkout';
  clearTimeout(idle);
  if (!p) return;
  $('who').querySelector('strong').textContent = p.name;
  const lines = [[`${p.card_no}・${p.kind}・已借 ${p.loans} / ${p.max_loans} 件`]];
  if (p.blocked) lines.push(['借書證已停權', 'no']);
  if (p.expired) lines.push(['借書證已過期', 'no']);
  if (p.overdue) lines.push([`有 ${p.overdue} 件逾期未還`, 'warn']);
  if (p.owed) lines.push([`未繳費用 ${p.owed} 元`, 'warn']);
  if (p.ready) lines.push([`有 ${p.ready} 件預約可以領取`, 'go']);
  $('who').querySelector('div').replaceChildren(...lines.map(l => el('p', ...l)));
  // 閒置太久就清掉，免得下一位的書借到這位名下
  idle = setTimeout(() => { if (who === p) clear(); }, 180000);
};
const clear = () => { show(null); $('card').value = ''; $('barcode').value = ''; (act() === 'checkout' ? $('card') : $('barcode')).focus(); };

// kind：yes 完成、go 要另外處理、warn 完成但有事要說、no 沒有完成
// 題名要標語言，報讀軟體才會用對的語音；bdi 隔開由右至左的文字
const title = d => { const b = el('bdi', d.title); if (d.lang) b.lang = d.lang; return b; };
// detail 是文字與節點的清單，會同時放進三個地方，所以每次都複製
const report = (kind, name, head, code, ...detail) => {
  $('ok').textContent = ''; $('bad').textContent = '';
  const say = e => { e.append(...detail.map(x => typeof x === 'string' ? x : x.cloneNode(true))); return e; };
  const b = el('b', ''); b.append(icon(name), head);
  $('latest').className = kind; $('latest').replaceChildren(b, say(el('p', '')), el('p', code));
  say($(kind === 'no' ? 'bad' : 'ok')).prepend(`${head}。`);
  const li = document.createElement('li'), t = el('span', ''); li.className = kind;
  t.append(el('b', head), '　'); say(t);
  li.append(icon(name), t, el('span', code, 'id')); $('log').prepend(li);
};
const call = async (path, body) => {
  const r = await fetch('/api/circ/' + path, body && { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
  if (r.status === 401) { location.href = '/login'; }
  const d = await r.json();
  if (!r.ok) throw new Error(d.error);
  return d;
};
const reason = e => e instanceof TypeError || e instanceof SyntaxError ? '連線失敗，請重新刷一次確認結果' : e.message;
const load = async card => {
  try { show(await call('cards/' + encodeURIComponent(card))); return true; }
  catch (e) { report('no', 'circle-x', '沒有找到讀者', card, reason(e)); $('card').value = '';
    // 條碼刷到一半時不搶游標，否則會被切成兩段
    if (!$('barcode').value) $('card').focus();
    return false; }
};
const day = s => new Date(s).toLocaleDateString('zh-TW', { timeZone: 'Asia/Taipei' });
const returned = (d, code) => {
  const n = d.next, fee = d.overdue ? `逾期歸還，產生費用 ${d.fine} 元。` : '';
  if (n?.status === 'ready') report('go', 'bookmark-check', `放到預約架，保留給 ${n.patron}`, code, '「', title(d), `」${fee}借書證 ${n.card}`);
  else if (n?.status === 'transfer') report('go', 'truck', `送往${n.branch}`, code, '「', title(d), `」有讀者在該館預約。${fee}`);
  else if (n) report('yes', 'circle-check', '預約已取消，可以上架', code, '「', title(d), `」館藏地：${d.home_branch}`);
  else if (d.overdue) report('warn', 'triangle-alert', d.fine ? `已歸還，逾期費用 ${d.fine} 元` : '已歸還，有逾期', code, '「', title(d), `」送回${d.home_branch}`);
  else report('yes', 'circle-check', '已歸還', code, '「', title(d), `」送回${d.home_branch}`);
};

f.addEventListener('change', e => { if (e.target.name === 'act') clear(); });
$('change').addEventListener('click', clear);
addEventListener('keydown', e => { if (e.key === 'Escape') clear(); });
f.addEventListener('submit', async e => {
  e.preventDefault();
  const a = act(), code = $('barcode').value.trim(), card = $('card').value.trim();
  if (a === 'checkout' && !who && !loading) {
    if (!card) return $('card').focus();
    // 游標先移走，掃描槍接著刷的條碼才不會接在證號後面
    $('barcode').focus();
    loading = load(card).finally(() => { loading = null; });
  }
  if (!code) return $('barcode').focus();
  $('barcode').value = ''; $('barcode').focus();
  if (loading && !await loading) return report('no', 'circle-x', '沒有借出', code, '沒有找到讀者，請重新刷借書證');
  const p = who;
  if (a === 'checkout' && !p) return report('no', 'circle-x', '沒有借出', code, '請先刷借書證');
  try {
    const d = await call(a, { card: p?.card_no ?? '', barcode: code });
    if (a === 'checkin') return returned(d, code);
    if (a === 'renew') return report('yes', 'circle-check', `已續借到 ${day(d.due_at)}`, code, '「', title(d), `」`);
    p.loans++;
    if (who === p) show(p);
    report('yes', 'circle-check', `已借給 ${p.name}`, code, '「', title(d), `」${day(d.due_at)} 到期`);
  } catch (err) { report('no', 'circle-x', { checkout: `沒有借出（${p?.name}）`, checkin: '沒有歸還', renew: '沒有續借' }[a], code, reason(err)); }
});
// 瀏覽器的 autofocus 會晚幾毫秒，開頁後馬上刷證可能漏掉第一個字
$('card').focus();
