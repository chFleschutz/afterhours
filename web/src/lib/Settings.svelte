<script lang="ts">
  import { untrack } from 'svelte';
  import { app } from './app.svelte';
  import { patterns, settingsKey, typed } from './drafts.svelte';
  import type { AppState } from './types/AppState';
  import type { Project } from './types/Project';
  import { closing } from './words';

  let { project, state: all, onclose }: { project: Project; state: AppState; onclose: () => void } = $props();

  // What the owner types stays, also when a new state arrives or they look at something else
  // meanwhile.
  const key = $derived(settingsKey(project.id));
  const before = untrack(() => typed(app.drafts.get(key)));
  let prepare = $state(untrack(() => before?.prepare ?? project.settings.prepare ?? ''));
  let implement = $state(untrack(() => before?.implement ?? project.settings.implement ?? ''));
  let gate = $state(untrack(() => before?.gate ?? project.settings.gate ?? ''));
  let checks = $state(untrack(() => before?.checks ?? project.settings.checks.join('\n')));
  let tests = $state(untrack(() => before?.tests ?? project.settings.tests.join('\n')));
  const changed = $derived(
    prepare.trim() !== (project.settings.prepare ?? '') ||
      implement.trim() !== (project.settings.implement ?? '') ||
      gate.trim() !== (project.settings.gate ?? '') ||
      patterns(checks).join('\n') !== project.settings.checks.join('\n') ||
      patterns(tests).join('\n') !== project.settings.tests.join('\n'),
  );
  const id = $props.id();
  const isOn = $derived(all.projects.some((other) => other.activity === 'working'));
  const running = $derived(all.working.filter((work) => work.project === project.id).length);

  function keep() {
    app.drafts.set(key, changed ? JSON.stringify({ prepare, implement, gate, checks, tests }) : '');
  }

  function done() {
    app.drafts.set(key, '');
    onclose();
  }

  function close() {
    const does = () => app.tell((core) => core.closeProject(project.id));
    const question = closing(project, running);
    if (question === null) return does();
    app.ask(question, { label: 'Close the project', does });
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    const settings = {
      prepare: prepare.trim() || null,
      implement: implement.trim() || null,
      gate: gate.trim() || null,
      checks: patterns(checks),
      tests: patterns(tests),
    };
    if (await app.act(project.id, { act: 'settings', settings }, { say: 'Saved. It applies from the next step on.' })) done();
  }
</script>

<section>
  <form onsubmit={save} oninput={keep}>
    <h2>This project</h2>
    <label for="{id}-prepare">Prepare new worktrees with</label>
    <input id="{id}-prepare" bind:value={prepare} placeholder="nothing" spellcheck="false" autocomplete="off" aria-describedby="{id}-prepare-help" />
    <p id="{id}-prepare-help">A command that Git Bash runs once in every new worktree, for example <code>npm ci</code>.</p>
    <label for="{id}-implement">Implement with</label>
    <input
      id="{id}-implement"
      bind:value={implement}
      placeholder={'/afterhours:implement {issue} auto'}
      spellcheck="false"
      autocomplete="off"
      aria-describedby="{id}-implement-help"
    />
    <p id="{id}-implement-help">A prompt of your own, with <code>{'{issue}'}</code> for the number. Empty: the one that comes with afterhours.</p>
    <label for="{id}-gate">Test a milestone with</label>
    <input id="{id}-gate" bind:value={gate} placeholder="nothing" spellcheck="false" autocomplete="off" aria-describedby="{id}-gate-help" />
    <p id="{id}-gate-help">A command that Git Bash runs on a milestone's branch: exit code 0 lets its pull request become ready.</p>
    <label for="{id}-checks">List every change of</label>
    <textarea id="{id}-checks" bind:value={checks} rows="3" placeholder="nothing" spellcheck="false" autocomplete="off" aria-describedby="{id}-checks-help"></textarea>
    <p id="{id}-checks-help">
      Files that say whether work is good: workflows, check scripts, reference images. A milestone's pull request names each one that
      its issues changed. One pattern per line, from the repository's root: <code>*</code> stays inside one folder, <code>**</code> crosses folders.
    </p>
    <label for="{id}-tests">List what is gone from</label>
    <textarea id="{id}-tests" bind:value={tests} rows="3" placeholder="nothing" spellcheck="false" autocomplete="off" aria-describedby="{id}-tests-help"></textarea>
    <p id="{id}-tests-help">Tests, for example <code>tests/**</code>. Only a deleted file or removed lines are named, not what is added.</p>
    <div class="buttons">
      <button class="b" class:p={changed} disabled={!changed || app.pending !== null}>Save</button>
      <button type="button" class="b q" onclick={done}>Cancel</button>
      <button type="button" class="b q end" onclick={close} title="Its folder, branches and history stay">
        Close this project
      </button>
    </div>
  </form>
  <div class="pc">
    <h2>All projects on this PC</h2>
    <label class="check">
      <input
        type="checkbox"
        checked={all.notifications}
        onchange={(event) => {
          const on = event.currentTarget.checked;
          app.tell((core) => core.setNotifications(on));
        }}
      />
      Windows notifications when something waits for you
    </label>
    <div class="buttons">
      {#if isOn}<button class="b s" onclick={() => app.tell((core) => core.pauseAll())}>Pause all projects</button>{/if}
      {#if all.paused_together}<button class="b s" onclick={() => app.tell((core) => core.resumeAll())}>Resume all projects</button>{/if}
      <button class="b s" onclick={() => app.tell((core) => core.quit())}>Quit afterhours</button>
      <span class="version">Version {all.version}</span>
    </div>
  </div>
</section>

<style>
  section {
    display: grid;
    gap: 20px;
    padding: 16px 18px 18px;
    border: 1px solid var(--line);
    border-radius: 8px;
    font-size: 13px;
    line-height: 20px;
  }
  label {
    display: block;
    margin-top: 10px;
    font-weight: 600;
  }
  input:not([type]),
  textarea {
    width: 100%;
    margin-top: 4px;
    padding: 5px 10px;
    border: 1px solid var(--line);
    border-radius: 6px;
    background: var(--raised);
    font: 12.5px/20px var(--mono);
  }
  textarea {
    display: block;
    resize: vertical;
  }
  input::placeholder,
  textarea::placeholder {
    color: var(--ink3);
    opacity: 1;
  }
  p {
    margin-top: 4px;
    color: var(--ink3);
    font-size: 12px;
  }
  .buttons {
    margin-top: 14px;
  }
  .end {
    margin-left: auto;
  }
  .pc {
    padding-top: 16px;
    border-top: 1px solid var(--line);
  }
  .check {
    display: flex;
    align-items: center;
    gap: 8px;
    width: fit-content;
    margin-top: 6px;
    font-weight: 400;
  }
  .check input {
    width: 15px;
    height: 15px;
    accent-color: var(--work);
  }
  .version {
    margin-left: auto;
    color: var(--ink3);
    font-size: 12px;
  }
</style>
