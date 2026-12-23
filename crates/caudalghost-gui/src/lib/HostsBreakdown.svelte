<script lang="ts">
  import { history } from '#lib/history.svelte.ts';
  import { live } from '#lib/live.svelte.ts';
  import { formatUnits } from '#lib/format.ts';
  import { withPct, restoPct } from '#lib/history-derive.ts';
  import Orden from '#lib/Orden.svelte';
  import { orden } from '#lib/orden.svelte.ts';

  const CAT = ['var(--cg-cat-1)', 'var(--cg-cat-2)', 'var(--cg-cat-3)', 'var(--cg-cat-4)', 'var(--cg-cat-5)'];
  const catColor = (i: number) => (i < CAT.length ? CAT[i] : 'var(--cg-cat-other)');

  const todos = $derived(history.hosts.map((h) => ({ name: h.host, rx: h.rx, tx: h.tx })));
  const hosts = $derived(withPct(todos, 10, orden.histHosts));
  const resto = $derived(restoPct(todos, hosts, orden.histHosts.campo));
</script>

<section class="panel">
  <div class="cab"><span class="lbl">Hosts · histórico{history.hostsAprox ? ' · aproximado' : ''}</span><Orden bind:orden={orden.histHosts} de="los hosts" /></div>
  {#if hosts.length > 0}
    <div class="stack">{#each hosts as h, i (h.name)}<i style="background:{catColor(i)};width:{h.pct}%"></i>{/each}</div>
    {#each hosts as h, i (h.name)}
      <div class="row"><span class="sw" style="background:{catColor(i)}"></span><span class="nm">{h.name}</span><span class="v rx">↓ {formatUnits(h.rx, live.units)}</span><span class="v tx">↑ {formatUnits(h.tx, live.units)}</span><span class="pct">{h.pct?.toFixed(0)}%</span></div>
    {/each}
    {#if history.hosts.length > hosts.length}<p class="note">+{history.hosts.length - hosts.length} hosts más · {resto.toFixed(0)}%</p>{/if}
    {#if history.hostsAprox}<p class="note">De hace más de 90 días solo queda el total de cada día UTC por host.</p>{/if}
  {:else if !live.ebpf}
    <p class="warn">Sin eBPF no puedo ver con qué hosts se habla. Arranca el daemon con privilegios (sudo).</p>
  {:else}
    <p class="empty">Aún no hay hosts registrados en este rango. En cuanto fluya tráfico DNS resuelto, aparecerán aquí.</p>
  {/if}
</section>

<style>
  .panel { background: var(--cg-surface); border: 1px solid var(--cg-border); border-radius: 10px; padding: 12px 14px; min-width: 0; }
  .lbl { font-size: 10px; text-transform: uppercase; letter-spacing: .06em; color: var(--cg-text-tertiary); }
  .cab { display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px; }
  .warn { color: var(--cg-warn); font-size: 12px; line-height: 1.4; }
  .empty { color: var(--cg-text-tertiary); font-size: 12px; }
  .stack { display: flex; background: var(--cg-bg); height: 7px; border-radius: 4px; overflow: hidden; margin-bottom: 9px; }
  .stack i { display: block; height: 100%; }
  .row { display: grid; grid-template-columns: 10px 1fr auto auto 32px; align-items: center; gap: 8px; font-size: 12px; color: var(--cg-text); padding: 2px 0; }
  .sw { width: 9px; height: 9px; border-radius: 2px; }
  .nm { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-family: var(--cg-font-mono); font-size: 11px; }
  .v { font-family: var(--cg-font-mono); font-variant-numeric: tabular-nums; font-size: 11px; }
  .v.rx { color: var(--cg-rx); } .v.tx { color: var(--cg-tx); }
  .note { font-size: 10px; line-height: 1.4; color: var(--cg-text-tertiary); margin: 6px 0 0; }
  .pct { font-family: var(--cg-font-mono); font-size: 10px; color: var(--cg-text-tertiary); text-align: right; }
</style>
