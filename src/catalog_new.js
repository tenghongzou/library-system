// 沒有 JavaScript 時表單照樣能用，只是沒有名稱建議、也不能加行
document.querySelectorAll('.names').forEach(box => {
  const list = box.querySelector('datalist');
  let timer, last = '', found = [];
  const show = row => {
    const v = row.querySelector('input').value.trim(), kind = row.querySelector('select').value;
    const hit = found.filter(x => x.match === v || x.name === v).filter(x => !kind || x.kind == kind);
    row.querySelector('small').textContent = hit.length === 1 ? `對應權威：${hit[0].name}（${hit[0].label}）` : '';
  };
  box.addEventListener('input', e => {
    const row = e.target.closest('.name'), q = e.target.value.split('--')[0].trim();
    if (e.target.tagName !== 'INPUT') return show(row);
    show(row);
    clearTimeout(timer);
    if (!q || q === last) return;
    timer = setTimeout(async () => {
      last = q;
      try {
        const r = await fetch('/api/authority?' + new URLSearchParams({ q, use: box.dataset.use }));
        if (!r.ok || last !== q) return;
        found = await r.json();
        list.replaceChildren(...found.map(x => new Option(x.match === x.name ? x.label : `${x.label}，即 ${x.name}`, x.match)));
        show(row);
      } catch { /* 建議只是輔助，失敗時照常輸入 */ }
    }, 200);
  });
  box.addEventListener('change', e => show(e.target.closest('.name')));
  const add = box.querySelector('button');
  add.hidden = false;
  add.addEventListener('click', () => {
    const row = box.querySelector('.name').cloneNode(true);
    row.querySelector('input').value = ''; row.querySelector('select').value = ''; row.querySelector('small').textContent = '';
    add.before(row); row.querySelector('input').focus();
  });
});
