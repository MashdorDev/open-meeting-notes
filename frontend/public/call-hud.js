// Draws the call prompt kept in src-tauri/src/call_hud.rs, which calls
// renderPrompt() again whenever the prompt changes.
const { invoke } = window.__TAURI_INTERNALS__;

// Same rule as src/lib/theme.ts; localStorage is shared with the main window.
function applyTheme() {
  const saved = localStorage.getItem('theme');
  const dark = saved === 'dark' || (saved !== 'light' && matchMedia('(prefers-color-scheme: dark)').matches);
  document.documentElement.classList.toggle('dark', dark);
}

async function renderPrompt() {
  const prompt = await invoke('call_hud_prompt');
  if (!prompt) return;
  applyTheme();
  document.getElementById('title').textContent = prompt.title;
  document.getElementById('detail').textContent = prompt.detail ?? '';
  const buttons = prompt.buttons.map(([action, label], index) => {
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = label;
    button.className = index === 0 && prompt.buttons.length > 1 ? 'main' : '';
    button.addEventListener('click', () => {
      for (const other of buttons) other.disabled = true;
      invoke('call_hud_action', { action });
    });
    return button;
  });
  document.getElementById('buttons').replaceChildren(...buttons);
  const card = document.getElementById('card');
  card.hidden = false;
  await invoke('call_hud_fit', { height: Math.ceil(card.getBoundingClientRect().bottom) + 12 });
}

document.addEventListener('contextmenu', (event) => event.preventDefault());
window.addEventListener('storage', applyTheme);
matchMedia('(prefers-color-scheme: dark)').addEventListener('change', applyTheme);
renderPrompt();
