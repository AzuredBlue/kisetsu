// Moves the items of a list to their new places when only their order changes, unless that happened while nobody was looking.
import { useLayoutEffect, useRef } from './ui.js';
import { catchingUp } from './store.js';

const MOVE_MS = 420;
const FAR_MS = 900;

// `ids` are the items in order, one for each child of `ref`.
export function useReorder(ref, ids) {
  const order = ids.join();
  const held = useRef(order);
  const before = useRef(null);
  if (held.current !== order) {
    const was = held.current.split(',');
    const same = ids.length > 1 && [...was].sort().join() === ids.map(String).sort().join();
    // The page still shows the old order while this one is worked out.
    before.current = same && ref.current && ref.current.children.length === was.length
      ? new Map([...ref.current.children].map((el, i) => [was[i], { left: el.offsetLeft, top: el.offsetTop, at: i }])) : null;
    held.current = order;
  }
  useLayoutEffect(() => {
    const places = before.current;
    before.current = null;
    if (!places || !ref.current || catchingUp() || window.matchMedia('(prefers-reduced-motion: reduce)').matches) return;
    [...ref.current.children].forEach((el, i) => {
      const was = places.get(String(ids[i]));
      if (!was) return;
      const [x, y] = [was.left - el.offsetLeft, was.top - el.offsetTop];
      if (!x && !y) return;
      // The one that changes places passes over those that only make room.
      const far = Math.abs(was.at - i) > 1;
      const lift = { transform: `translate(${x * 0.96}px, ${y * 0.96 - 8}px) scale(1.04)`, offset: 0.2, zIndex: 5, easing: 'cubic-bezier(.45, 0, .15, 1)' };
      el.animate(
        far ? [{ transform: `translate(${x}px, ${y}px)`, zIndex: 5, easing: 'ease-out' }, lift, { transform: 'none', zIndex: 5 }] : [{ transform: `translate(${x}px, ${y}px)` }, { transform: 'none' }],
        { duration: far ? FAR_MS : MOVE_MS, delay: far ? 0 : FAR_MS * 0.2, fill: 'backwards', easing: far ? 'linear' : 'cubic-bezier(.2, .8, .2, 1)' },
      );
    });
  }, [order]);
}
