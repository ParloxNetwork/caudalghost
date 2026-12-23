import { expect, test } from 'vitest';
import { smoothNow, flowRange, liveTicks, liveLabel } from './live-axis';

test('smoothNow avanza con el tiempo y se congela en lead', () => {
  expect(smoothNow(1000, 0.5, 1.25)).toBe(1000.5);   // dentro del lead
  expect(smoothNow(1000, 3, 1.25)).toBe(1001.25);    // se congela en latest+lead
  expect(smoothNow(1000, -1, 1.25)).toBe(1000);      // elapsed negativo → latest
});

test('el gráfico avanza parejo desde la primera muestra, sin saltos hacia atrás', () => {
  // El daemon acaba de arrancar: llega una muestra por segundo y se pinta a 60 cuadros/s.
  // Se sigue un punto cualquiera (la primera muestra) por la pantalla, de 1000 px de ancho.
  const ts: number[] = [];
  let antes = Infinity;
  for (let s = 0; s < 75; s++) {
    ts.push(5000 + s);
    if (ts.length > 60) ts.shift();
    for (let f = 0; f < 60; f++) {
      const { min, max } = flowRange(ts[ts.length - 1], f / 60);
      const x = ((5000 - min) / (max - min)) * 1000;
      const paso = antes - x;
      if (antes !== Infinity) {
        expect(paso, `segundo ${s}, cuadro ${f}`).toBeGreaterThanOrEqual(-1e-6); // nunca retrocede
        expect(paso, `segundo ${s}, cuadro ${f}`).toBeLessThan(1); // ni da tirones
      }
      antes = x;
    }
  }
});

test('la ventana en vivo mide siempre lo mismo', () => {
  for (const [ultima, pasado] of [[7, 0], [7, 0.9], [59, 0], [5000, 3]]) {
    const { min, max } = flowRange(ultima, pasado);
    expect(max - min).toBe(59);
  }
  expect(flowRange(59, 0).min).toBe(0); // con 60 muestras, la más antigua cae justo en el borde
});

test('liveTicks: offsets fijos desde max, ascendente, dentro de [min,max]', () => {
  expect(liveTicks(40, 100, 15)).toEqual([40, 55, 70, 85, 100]);
  expect(liveTicks(100, 100, 15)).toEqual([100]);
});

test('liveLabel: relativo al ahora (max)', () => {
  expect(liveLabel(100, 100)).toBe('ahora');
  expect(liveLabel(85, 100)).toBe('15s');
  expect(liveLabel(40, 100)).toBe('1 min');   // 60s
  expect(liveLabel(10, 100)).toBe('1 min');   // 90s → floor
  expect(liveLabel(41, 100)).toBe('59s');    // último antes del corte a minutos
  expect(liveLabel(105, 100)).toBe('ahora'); // t > max (ago negativo) → ahora
});
