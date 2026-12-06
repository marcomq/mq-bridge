export function registerDismissOnOutsideClick(
  isOpen: () => boolean,
  onDismiss: () => void,
  containerSelector = ".add-menu-container",
) {
  const handler = (event: MouseEvent) => {
    const target = event.target;
    const insideContainer = target instanceof HTMLElement && target.closest(containerSelector);
    if (isOpen() && !insideContainer) {
      onDismiss();
    }
  };

  let attached = false;
  // Defer attaching so the click that opened the menu finishes bubbling first,
  // otherwise it would reach this handler and immediately dismiss the menu.
  const timerId = setTimeout(() => {
    window.addEventListener("click", handler);
    attached = true;
  }, 0);

  return () => {
    clearTimeout(timerId);
    if (attached) {
      window.removeEventListener("click", handler);
    }
  };
}

export function startSidebarResize(
  event: MouseEvent,
  container: HTMLElement | null,
  onWidthChange: (width: number) => void,
) {
  event.preventDefault();
  const containerRect = container?.getBoundingClientRect();
  if (!containerRect) return;

  const minWidth = 220;
  const maxWidth = Math.max(minWidth, Math.min(640, Math.floor(containerRect.width * 0.6)));

  const onMove = (moveEvent: MouseEvent) => {
    const nextWidth = Math.min(maxWidth, Math.max(minWidth, moveEvent.clientX - containerRect.left));
    onWidthChange(nextWidth);
  };

  const onUp = () => {
    window.removeEventListener("mousemove", onMove);
    window.removeEventListener("mouseup", onUp);
  };

  window.addEventListener("mousemove", onMove);
  window.addEventListener("mouseup", onUp);
}

export function groupDisplayLabel(label: string, endpointType?: string) {
  const prefix = endpointType ? `${endpointType} ` : "";
  return prefix && label.startsWith(prefix) ? label.slice(prefix.length) : label;
}

// Caret + badge column, so first-level children line up with their group's label.
const TREE_FIRST_INDENT = 70;
const TREE_NESTED_INDENT = 14;

function treeGuideWidth(depth: number) {
  return depth === 0 ? 0 : TREE_FIRST_INDENT + (depth - 1) * TREE_NESTED_INDENT;
}

// --branch-x sits under the parent group's caret.
export function treeGuideStyle(depth: number) {
  return `width:${treeGuideWidth(depth)}px;--branch-x:${treeGuideWidth(depth - 1) + 12}px;`;
}

export function isLastSibling(rows: Array<{ depth: number }>, index: number) {
  const depth = rows[index].depth;
  for (let next = index + 1; next < rows.length; next += 1) {
    if (rows[next].depth < depth) return true;
    if (rows[next].depth === depth) return false;
  }
  return true;
}
