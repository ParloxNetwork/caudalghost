import { expect, test } from 'vitest';
import { withPct, restoPct, ifaceItems, resetHistory, rangeToken, prettyRangeLabel } from './history-derive';

test('el porcentaje es sobre todo el rango, no sobre las filas visibles', () => {
  const cien = Array.from({ length: 100 }, (_, i) => ({ name: `app${i}`, rx: 1000, tx: 0 }));
  const r = withPct(cien, 10);
  expect(r.length).toBe(10);
  expect(r[0].pct).toBeCloseTo(1); // antes decía 10 %
});
test('withPct ordena por total y tolera un rango sin tráfico', () => {
  const r = withPct([{ name: 'a', rx: 1, tx: 0 }, { name: 'b', rx: 2, tx: 1 }]);
  expect(r.map((x) => [x.name, x.pct])).toEqual([['b', 75], ['a', 25]]);
  expect(withPct([{ name: 'a', rx: 0, tx: 0 }])[0].pct).toBe(0);
  expect(withPct([])).toEqual([]);
});
test('lo que no suma se lista al final y sin porcentaje', () => {
  const total = [{ iface: 'lo', rx: 900, tx: 900 }, { iface: 'wg0', rx: 500, tx: 0 }, { iface: 'enp3s0', rx: 220, tx: 0 }, { iface: 'wlp2s0', rx: 780, tx: 0 }];
  const filas = (showAll: boolean) => withPct(ifaceItems(total, ['enp3s0', 'wlp2s0'], showAll), Infinity).map((r) => [r.name, r.pct]);
  expect(filas(false)).toEqual([['wlp2s0', 78], ['enp3s0', 22], ['wg0', null]]);
  expect(filas(true)).toEqual([['wlp2s0', 78], ['enp3s0', 22], ['lo', null], ['wg0', null]]);
});

test('resetHistory vacía series/total/apps/hosts in-place', () => {
  const h = { series: [{ ts: 1, rx: 2, tx: 3 }], total: [{ iface: 'eth0', rx: 1, tx: 1 }], suman: ['eth0'], red: { rx: 1, tx: 1 }, apps: [{ app: 'x', rx: 1, tx: 1 }], hosts: [{ host: 'y', rx: 1, tx: 1 }] };
  resetHistory(h);
  expect(h).toEqual({ series: [], total: [], suman: [], red: { rx: 0, tx: 0 }, apps: [], hosts: [] });
});

const RS = [{ token: '7d', label: '7 días' }, { token: 'ayer', label: 'ayer' }];

test('rangeToken válido e inválido', () => {
  expect(rangeToken('2026-06-01', '2026-06-05')).toBe('rango:2026-06-01:2026-06-05');
  expect(rangeToken('2026-06-05', '2026-06-01')).toBeNull(); // desde > hasta
  expect(rangeToken('', '2026-06-05')).toBeNull();
  expect(rangeToken('2026-06-01', '2026-06-01')).toBe('rango:2026-06-01:2026-06-01'); // un día vale
});

test('prettyRangeLabel', () => {
  expect(prettyRangeLabel('7d', RS)).toBe('7 días');
  expect(prettyRangeLabel('dia:2026-06-01', RS)).toBe('2026-06-01');
  expect(prettyRangeLabel('rango:2026-06-01:2026-06-05', RS)).toBe('2026-06-01 – 2026-06-05');
  expect(prettyRangeLabel('desconocido', RS)).toBe('desconocido');
});

test('lo que no cabe en la lista: su parte del total, y nada si no hubo tráfico', () => {
  const doce = Array.from({ length: 12 }, (_, i) => ({ name: `app${i}`, rx: i < 10 ? 9 : 5, tx: 0 }));
  const resto = (campo: 'rx' | 'tx', asc: boolean) => Math.round(restoPct(doce, withPct(doce, 10, { campo, asc }), campo));
  expect(resto('rx', false)).toBe(10); // 10 de 100
  expect(resto('rx', true)).toBe(18); // de menor a mayor quedan fuera dos de las grandes
  expect(resto('tx', false)).toBe(0); // nadie subió: decía «100 %»
});
