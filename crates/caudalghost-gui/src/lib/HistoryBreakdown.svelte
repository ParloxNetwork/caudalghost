<script lang="ts">
  import { history } from '#lib/history.svelte.ts';
  import { live } from '#lib/live.svelte.ts';
  import { formatUnits } from '#lib/format.ts';
  import { withPct, restoPct, ifaceItems } from '#lib/history-derive.ts';
  import Orden from '#lib/Orden.svelte';
  import { orden } from '#lib/orden.svelte.ts';

  const CAT = ['var(--cg-cat-1)', 'var(--cg-cat-2)', 'var(--cg-cat-3)', 'var(--cg-cat-4)', 'var(--cg-cat-5)'];
  const catColor = (i: number) => (i < CAT.length ? CAT[i] : 'var(--cg-cat-other)');

  const todas = $derived(history.apps.map((a) => ({ name: a.app, rx: a.rx, tx: a.tx })));
  const apps = $derived(withPct(todas, 10, orden.histApps));
  // Interfaces del histórico: sin recorte (ilimitadas). Apps sí al top 10.
  const ifaces = $derived(withPct(ifaceItems(history.total, history.suman, live.showAll), Infinity, orden.histIfaces));
  // Lo que mueven las apps que no caben en la lista: así los % visibles y este suman 100.
  const resto = $derived(restoPct(todas, apps, orden.histApps.campo));
</script>

<div class="grid">
  <section class="panel">
    <div class="cab"><span class="lbl">apps · histórico</span><Orden bind:orden={orden.histApps} de="las apps" /></div>
    {#if apps.length > 0}
      <div class="stack">{#each apps as a, i (a.name)}<i style="background:{catColor(i)};width:{a.pct}%"></i>{/each}</div>
      {#each apps as a, i (a.name)}
        <div class="row"><span class="sw" style="background:{catColor(i)}"></span><span class="nm">{a.name}</span><span class="v rx">↓ {formatUnits(a.rx, live.units)}</span><span class="v tx">↑ {formatUnits(a.tx, live.units)}</span><span class="pct">{a.pct?.toFixed(0)}%</span></div>
      {/each}
      {#if history.apps.length > apps.length}<p class="note">+{history.apps.length - apps.length} apps más · {resto.toFixed(0)}%</p>{/if}
    {:else if !live.ebpf}
      <p class="warn">Sin eBPF no puedo ver qué app consume. Arranca el daemon con privilegios (sudo) y volverán a aparecer.</p>
    {:else}
      <p class="empty">Sin apps en este rango.</p>
    {/if}
  </section>
  <section class="panel">
    <div class="cab"><span class="lbl">interfaces · histórico</span><Orden bind:orden={orden.histIfaces} de="las interfaces" /></div>
    {#if ifaces.length === 0}
      <p class="empty">Sin datos en este rango.</p>
    {:else}
      <div class="stack">{#each ifaces.filter((r) => r.pct !== null) as r, i (r.name)}<i style="background:{catColor(i)};width:{r.pct}%"></i>{/each}</div>
      {#each ifaces as r, i (r.name)}
        <div class="row" class:off={r.pct === null}><span class="sw" style="background:{r.pct === null ? 'transparent' : catColor(i)}"></span><span class="nm">{r.name}</span><span class="v rx">↓ {formatUnits(r.rx, live.units)}</span><span class="v tx">↑ {formatUnits(r.tx, live.units)}</span><span class="pct">{r.pct === null ? '—' : `${r.pct.toFixed(0)}%`}</span></div>
      {/each}
      {#if ifaces.some((r) => r.pct === null)}<p class="note">En gris: no suman al total. Son tráfico interno, o VPN y puentes que ya pasan por la red física.</p>{/if}
    {/if}
  </section>
</div>

<style>
  .grid { display: grid; grid-template-columns: 1fr 1fr; gap: 14px; }
  @media (max-width: 680px) { .grid { grid-template-columns: 1fr; } }
  .panel { background: var(--cg-surface); border: 1px solid var(--cg-border); border-radius: 10px; padding: 12px 14px; min-width: 0; }
  .lbl { font-size: 10px; text-transform: uppercase; letter-spacing: .06em; color: var(--cg-text-tertiary); }
  .cab { display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px; }
  .warn { color: var(--cg-warn); font-size: 12px; line-height: 1.4; }
  .empty { color: var(--cg-text-tertiary); font-size: 12px; }
  .stack { display: flex; background: var(--cg-bg); height: 7px; border-radius: 4px; overflow: hidden; margin-bottom: 9px; }
  .stack i { display: block; height: 100%; }
  .row { display: grid; grid-template-columns: 10px 1fr auto auto 32px; align-items: center; gap: 8px; font-size: 12px; color: var(--cg-text); padding: 2px 0; }
  .sw { width: 9px; height: 9px; border-radius: 2px; }
  .nm { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .v { font-family: var(--cg-font-mono); font-variant-numeric: tabular-nums; font-size: 11px; }
  .v.rx { color: var(--cg-rx); } .v.tx { color: var(--cg-tx); }
  .row.off, .row.off .v { color: var(--cg-text-tertiary); }
  .note { font-size: 10px; line-height: 1.4; color: var(--cg-text-tertiary); margin: 6px 0 0; }
  .pct { font-family: var(--cg-font-mono); font-size: 10px; color: var(--cg-text-tertiary); text-align: right; }
</style>
