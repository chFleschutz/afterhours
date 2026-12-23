<script lang="ts">
  import { app } from './lib/app.svelte';
  import IssuePane from './lib/IssuePane.svelte';
  import LoosePane from './lib/LoosePane.svelte';
  import MilestonePane from './lib/MilestonePane.svelte';
  import OtherPane from './lib/OtherPane.svelte';
  import { findIssue, keyOf, projectOf, turnPlaces } from './lib/place';
  import ProjectPane from './lib/ProjectPane.svelte';
  import QuietPane from './lib/QuietPane.svelte';
  import Sidebar from './lib/Sidebar.svelte';
  import Welcome from './lib/Welcome.svelte';

  const all = $derived(app.state);
  const place = $derived(app.place);
  const project = $derived(all && place.project !== '' ? projectOf(all, place.project) : null);
  const found = $derived(project && place.kind === 'issue' ? findIssue(project, place.id) : null);
  const milestone = $derived(project && place.kind === 'milestone' ? (project.milestones.find((other) => other.title === place.id) ?? null) : null);

  // As many as the list has rows for them.
  const turns = $derived(all ? turnPlaces(all).length : 0);
  $effect(() => {
    document.title = turns > 0 ? `(${turns}) afterhours` : 'afterhours';
  });

  let away = $state(!document.hasFocus());

  /** Up and down through the list, wherever the pane is. */
  function move(by: 1 | -1) {
    const rows = [...document.querySelectorAll<HTMLElement>('[data-row]')];
    const focused = rows.indexOf(document.activeElement as HTMLElement);
    const at = focused >= 0 ? focused : rows.findIndex((row) => row.tabIndex === 0);
    const to = rows[at < 0 ? 0 : at + by];
    if (!to) return;
    to.focus({ preventScroll: true });
    to.scrollIntoView({ block: 'nearest' });
    const wasOpen = app.open;
    to.click();
    // With one column, moving in the list does not leave it.
    app.open = wasOpen;
  }

  /** Between the list and the pane, as in other Windows apps. */
  function across() {
    const isInList = !!document.activeElement?.closest('aside');
    document.querySelector<HTMLElement>(isInList ? 'main [tabindex="0"], main button' : '[data-row][tabindex="0"]')?.focus();
  }

  function pressed(event: KeyboardEvent) {
    if (event.defaultPrevented || event.isComposing) return;
    const target = event.target as HTMLElement;
    if ((event.ctrlKey || event.metaKey) && !event.shiftKey && !event.altKey && event.key.toLowerCase() === 'o') {
      event.preventDefault();
      app.openFolder();
      return;
    }
    if (event.ctrlKey || event.metaKey || event.altKey) return;
    if (event.key === 'F6') {
      event.preventDefault();
      across();
      return;
    }
    if (event.key === 'Escape') {
      if (app.notice) app.notice = null;
      else if (target.matches('textarea, input')) target.blur();
      else app.back();
      return;
    }
    if (target.closest('textarea, input, select')) return;
    const isRow = target.matches('[data-row]');
    switch (event.key) {
      case 'ArrowDown':
      case 'ArrowUp':
        // In the pane the arrows scroll.
        if (target !== document.body && !target.closest('aside')) return;
        move(event.key === 'ArrowDown' ? 1 : -1);
        break;
      case 'Enter':
        // Every other button does what it says.
        if (target !== document.body && !isRow) return;
        if (isRow) target.click();
        app.focusBox();
        break;
      case 'n':
        app.next();
        break;
      case 'g':
        document.querySelector<HTMLElement>('[data-github]')?.click();
        break;
      default:
        return;
    }
    event.preventDefault();
  }

  let before = '';

  /**
   * Links open in the browser, never in this window. A click with the mouse on something that
   * waits for words puts the cursor there; the keys may only walk by (`detail` is 0 for them).
   */
  function clicked(event: MouseEvent) {
    const link = (event.target as Element).closest?.('a[href]');
    if (!link) {
      if (event.detail > 0 && keyOf(app.place) !== before) app.focusBox(true);
      return;
    }
    event.preventDefault();
    app.tell((core) => core.openLink(link.getAttribute('href')!));
  }
</script>

<svelte:window
  onkeydown={pressed}
  onpointerdown={() => (before = keyOf(app.place))}
  onclick={clicked}
  onauxclick={clicked}
  onfocus={() => {
    away = false;
    app.returned();
  }}
  onblur={() => (away = true)}
  ondragover={(event) => event.preventDefault()}
  ondrop={(event) => event.preventDefault()}
/>

<div class="app" class:away class:open={app.open} class:alone={!all || all.projects.length === 0}>
  {#if app.broken && !all}
    <p class="broken" role="alert">The window cannot reach the app: {app.broken}</p>
  {:else if all && all.projects.length === 0}
    <Welcome />
  {:else if all}
    <Sidebar state={all} />
    <div class="pane">
      {#if place.kind === 'quiet'}
        <QuietPane state={all} />
      {:else if !project}
        {#if all.turns.some((turn) => turn.project === place.project)}<OtherPane {place} state={all} />{:else}<main class="empty"></main>{/if}
      {:else}
        <!-- Another item begins anew: its tab, its folds, where it is scrolled to. -->
        {#key keyOf(place)}
          {#if place.kind === 'project'}
            <ProjectPane {project} state={all} />
          {:else if place.kind === 'loose'}
            <LoosePane {project} />
          {:else if found}
            <IssuePane {project} {found} />
          {:else if milestone}
            <MilestonePane {project} {milestone} />
          {:else}
            <OtherPane {place} state={all} />
          {/if}
        {/key}
      {/if}
    </div>
  {/if}
  {#if app.dragging}<div class="drop" aria-hidden="true">Drop a folder to open it</div>{/if}
  <div class="toasts" role="status">{#if app.toast}<p class="toast">{app.toast}</p>{/if}</div>
</div>

<style>
  .app {
    position: relative;
    display: grid;
    grid-template-columns: 340px minmax(0, 1fr);
    height: 100%;
  }
  .alone {
    grid-template-columns: minmax(0, 1fr);
  }
  .pane {
    display: grid;
    grid-template: minmax(0, 1fr) / minmax(0, 1fr);
    min-height: 0;
  }
  .empty {
    background: var(--sheet);
  }
  .broken {
    align-self: center;
    justify-self: center;
    max-width: 60ch;
    padding: 24px;
  }
  .toasts {
    position: absolute;
    left: 12px;
    bottom: 50px;
    z-index: 10;
    width: 316px;
    max-width: calc(100% - 24px);
  }
  .toast {
    padding: 9px 14px;
    border-radius: 8px;
    background: var(--ink);
    color: var(--sheet);
    box-shadow: 0 8px 28px #0006;
    animation: rise 160ms cubic-bezier(0.2, 0, 0, 1);
  }
  @keyframes rise {
    from {
      opacity: 0;
      transform: translateY(6px);
    }
  }
  .drop {
    position: absolute;
    inset: 0;
    z-index: 20;
    display: grid;
    place-items: center;
    border: 2px solid var(--work);
    background: color-mix(in srgb, var(--desk) 82%, transparent);
    font: 600 21px/28px var(--display);
  }
  @media (max-width: 820px) {
    .app {
      grid-template-columns: minmax(0, 1fr);
    }
    .app:not(.alone).open > :global(aside),
    .app:not(.open) > .pane {
      display: none;
    }
    /* Below, there is the box or the list's foot. */
    .toasts {
      top: 10px;
      bottom: auto;
      left: auto;
      right: 12px;
    }
  }
</style>
