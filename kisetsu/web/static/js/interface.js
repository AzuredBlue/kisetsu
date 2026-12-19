// Which of the two interfaces this page was loaded with: Material 3 or Classic. index.html picks it before the first
// paint, with its stylesheets and font, so changing it loads the page again.
const KEY = 'kisetsu_ui';

export const isM3 = document.documentElement.dataset.ui !== 'classic';
export const currentInterface = isM3 ? 'm3' : 'classic';

export function setInterface(value) {
  if (value === currentInterface) return;
  try { localStorage.setItem(KEY, value); } catch (err) { return; }
  location.reload();
}
