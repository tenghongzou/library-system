const $ = id => document.getElementById(id), f = $('f');
$('token').value = sessionStorage.getItem('token') || '';
const act = () => f.elements.act.value;
f.addEventListener('change', () => { $('cardrow').hidden = act() !== 'checkout'; });
f.addEventListener('submit', async e => {
  e.preventDefault();
  sessionStorage.setItem('token', $('token').value);
  const code = $('barcode').value.trim(), a = act(), li = document.createElement('li');
  // 掃描槍連續刷，先清空並保持游標，不等伺服器回應
  $('barcode').value = ''; $('barcode').focus();
  let msg;
  try {
    const r = await fetch('/api/circ/' + a, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ' + $('token').value },
      body: JSON.stringify({ card: $('card').value.trim(), barcode: code }),
    });
    const d = await r.json();
    li.className = r.ok && !d.overdue ? 'yes' : 'no';
    msg = !r.ok ? '未完成：' + d.error
      : a === 'checkin' ? `已歸還「${d.title}」${d.overdue ? '（逾期）' : ''}，送回${d.home_branch}`
      : `${a === 'renew' ? '已續借' : '已借出'}「${d.title}」，${new Date(d.due_at).toLocaleDateString('zh-TW', { timeZone: 'Asia/Taipei' })} 到期`;
  } catch { li.className = 'no'; msg = '連線失敗，請重新刷一次確認結果'; }
  li.textContent = code + '　' + msg;
  $('log').prepend(li);
});
