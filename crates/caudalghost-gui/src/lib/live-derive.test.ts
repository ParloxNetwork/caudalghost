import { expect, test } from 'vitest';
import { throughputSeries, currentRate, topApps, topHosts, ifaceRows, windowSecs, perSecond, type Sample } from './live-derive';

const S: Sample[] = [
  { ts: 1, deltas: [{ iface: 'eth0', rx: 10, tx: 5 }, { iface: 'lo', rx: 99, tx: 99 }], apps: [{ app: 'firefox', rx: 8, tx: 4 }], flows: [{ app: 'firefox', host: 'github.com', rx: 5, tx: 2 }] },
  { ts: 2, deltas: [{ iface: 'eth0', rx: 20, tx: 5 }, { iface: 'wlan0', rx: 100, tx: 50 }], apps: [{ app: 'firefox', rx: 12, tx: 6 }], flows: [{ app: 'firefox', host: 'github.com', rx: 3, tx: 1 }, { app: 'spotify', host: 'scdn.co', rx: 30, tx: 0 }] },
];
// Las que suman las decide el daemon; aquí wg0 es una VPN que viaja dentro de wlan0.
const FISICAS = ['eth0', 'wlan0'];
const CON_VPN: Sample[] = [{ ts: 1, deltas: [{ iface: 'lo', rx: 500, tx: 500 }, { iface: 'wg0', rx: 100, tx: 10 }, { iface: 'wlan0', rx: 105, tx: 11 }], apps: [] }];
test('la gráfica y la tasa solo suman lo que cuenta en el total', () => {
  expect(throughputSeries(S, FISICAS).rx).toEqual([10, 120]);
  expect(currentRate(S, FISICAS)).toEqual({ rx: 120, tx: 55 });
  expect(throughputSeries(CON_VPN, ['wlan0'])).toEqual({ ts: [1], rx: [105], tx: [11] });
  expect(currentRate(CON_VPN, ['wlan0'])).toEqual({ rx: 105, tx: 11 });
});
test('la ventana son los segundos que hay', () => {
  const n = (k: number): Sample[] => Array.from({ length: k }, (_, i) => ({ ts: i, deltas: [], apps: [] }));
  expect(windowSecs(n(0))).toBe(1); // nunca divide entre cero
  expect(windowSecs(n(12))).toBe(12);
  expect(windowSecs(n(60))).toBe(60);
});
test('un total de la ventana se muestra por segundo dividido entre la ventana', () => {
  // 6 MB en 60 s son 100 kB/s, no 6 MB/s.
  const hosts = [{ host: 'github.com', rx: 6_000_000, tx: 60 }];
  expect(perSecond(hosts, 60)).toEqual([{ host: 'github.com', rx: 100_000, tx: 1 }]);
});
test('topApps agrega', () => { expect(topApps(S)[0]).toEqual({ app: 'firefox', rx: 20, tx: 10 }); });
test('topHosts agrega flows', () => {
  const h = topHosts(S);
  expect(h.find((x) => x.host === 'github.com')).toEqual({ host: 'github.com', rx: 8, tx: 3 });
  expect(h[0]).toEqual({ host: 'scdn.co', rx: 30, tx: 0 }); // mayor total primero
});
test('topHosts tolera samples sin flows', () => { expect(topHosts([{ ts: 1, deltas: [], apps: [] }])).toEqual([]); });
test('ifaceRows alinea wlan0 tardía', () => {
  const r = ifaceRows(S, FISICAS, false);
  const wlan = r.find((x) => x.iface === 'wlan0')!;
  expect(wlan.serie).toEqual([0, 150]);
});
test('ifaceRows lista primero las que suman y marca el resto', () => {
  const nombres = (showAll: boolean) => ifaceRows(CON_VPN, ['wlan0'], showAll).map((r) => [r.iface, r.suma]);
  expect(nombres(false)).toEqual([['wlan0', true], ['wg0', false]]);
  expect(nombres(true)).toEqual([['wlan0', true], ['lo', false], ['wg0', false]]);
});
test('topApps corta al top 10 por defecto', () => {
  const many: Sample = { ts: 1, deltas: [], apps: Array.from({ length: 15 }, (_, i) => ({ app: `app${i}`, rx: i, tx: 0 })) };
  expect(topApps([many]).length).toBe(10);
});
test('topHosts corta al top 10 por defecto', () => {
  const many: Sample = { ts: 1, deltas: [], apps: [], flows: Array.from({ length: 15 }, (_, i) => ({ app: 'a', host: `h${i}`, rx: i, tx: 0 })) };
  expect(topHosts([many]).length).toBe(10);
});
