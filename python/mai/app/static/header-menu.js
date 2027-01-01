(() => {
  'use strict';
  const byId = id => document.getElementById(id);
  const root = byId('header-menu'), toggle = byId('header-menu-toggle'), panel = byId('header-menu-panel');
  const model = byId('model-select'), voice = byId('tts-voice-select');
  const select = byId('menu-custom-select'), search = byId('menu-option-search'), options = byId('menu-options');
  const sections = [...panel.querySelectorAll('[data-menu-section]')];
  const names = {local:'Local (llama.cpp)',openrouter:'OpenRouter',vercel:'Vercel AI Gateway',requesty:'Requesty',openai:'OpenAI',anthropic:'Anthropic'};
  const providerOf = id => {
    const prefix = id.split(':',1)[0];
    return prefix !== 'local' && Object.hasOwn(names,prefix) && id.includes(':') ? prefix : 'local';
  };
  const nativeOptions = el => [...el.options].filter(o => el === voice || o.value).map(o => ({value:o.value,label:o.textContent,disabled:o.disabled}));
  const activeProvider = () => model.value ? providerOf(model.value) : '';
  let section = '', filter = '';
  function providers() {
    return [...new Set(nativeOptions(model).map(o => providerOf(o.value)))].map(value => ({value,label:names[value]}));
  }
  function sync() {
    const available = providers();
    if (!available.some(o => o.value === filter)) filter = activeProvider();
    byId('menu-provider-current').textContent = names[activeProvider()] || '';
    byId('menu-model-current').textContent = model.selectedOptions[0]?.textContent || '';
    byId('menu-voice-current').textContent = voice.selectedOptions[0]?.textContent || '';
    if (!panel.hidden && section) render();
  }
  function render() {
    const source = section === 'provider' ? providers() : section === 'model' ? nativeOptions(model).filter(o => providerOf(o.value) === filter) : nativeOptions(voice);
    const value = section === 'provider' ? filter : section === 'model' ? model.value : voice.value;
    const disabled = section === 'voice' ? voice.disabled : model.disabled;
    search.hidden = section !== 'model';
    const query = search.hidden ? '' : search.value.trim().toLowerCase();
    options.replaceChildren();
    for (const item of source) {
      if (query && !item.label.toLowerCase().includes(query) && !item.value.toLowerCase().includes(query)) continue;
      const button = document.createElement('button');
      button.type = 'button'; button.className = 'menu-option'; button.setAttribute('role','option');
      button.setAttribute('aria-selected',String(item.value === value));
      button.disabled = disabled || !!item.disabled;
      button.textContent = item.label;
      button.addEventListener('click',() => {
        if (section === 'provider') {
          filter = item.value;
          openSection('model');
          return;
        }
        const native = section === 'model' ? model : voice;
        native.value = item.value;
        native.dispatchEvent(new Event('change',{bubbles:true}));
        close();
        sync();
      });
      options.append(button);
    }
    if (!options.childElementCount) {
      const empty = document.createElement('div');
      empty.className = 'menu-empty'; empty.textContent = query ? 'No matching options' : 'No available options';
      options.append(empty);
    }
  }
  function openSection(name) {
    section = name; search.value = '';
    sections.forEach(button => button.setAttribute('aria-expanded',String(button.dataset.menuSection === section)));
    select.hidden = !section;
    if (section) render();
  }
  function close(focus = false) {
    panel.hidden = true; toggle.setAttribute('aria-expanded','false'); openSection('');
    if (focus) toggle.focus();
  }
  toggle.addEventListener('click',() => {
    if (!panel.hidden) return close();
    filter = activeProvider(); panel.hidden = false; toggle.setAttribute('aria-expanded','true'); sync();
  });
  sections.forEach(button => button.addEventListener('click',() => openSection(section === button.dataset.menuSection ? '' : button.dataset.menuSection)));
  search.addEventListener('input',render);
  document.addEventListener('click',event => { if (!event.composedPath().includes(root)) close(); });
  document.addEventListener('keydown',event => {
    if (!panel.hidden && event.key === 'Escape') { event.preventDefault(); close(true); }
  });
  for (const native of [model,voice]) {
    native.addEventListener('change',() => queueMicrotask(sync));
    new MutationObserver(sync).observe(native,{childList:true,subtree:true,attributes:true});
  }
  sync();
})();
