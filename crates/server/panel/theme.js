// Обычный скрипт, а не модуль: он стоит в начале страницы и успевает до первой отрисовки.
// Исходная тема тёмная, светлую ставит атрибут на <html>.
(() => {
  const KEY = 'hc.theme';
  const root = document.documentElement;
  const saved = () => { try { return localStorage.getItem(KEY) === 'light'; } catch { return false; } };
  const show = (light) => {
    if (light) root.dataset.theme = 'light'; else delete root.dataset.theme;
    document.querySelector('meta[name=color-scheme]').content = light ? 'light' : 'dark';
    document.querySelector('meta[name=theme-color]').content = light ? '#f4f5f4' : '#15191a';
    dispatchEvent(new Event('theme'));
  };
  window.theme = {
    get light() { return root.dataset.theme === 'light'; },
    set(light) {
      try { localStorage.setItem(KEY, light ? 'light' : 'dark'); } catch { /* до конца этой страницы */ }
      show(light);
    },
  };
  show(saved());
  // Переключили в другой вкладке.
  addEventListener('storage', (e) => { if (e.key === KEY || e.key === null) show(saved()); });
})();
