import { $, icon } from "/api/dashboard/view.js";

const visible = new Map();
const duration = 5000;

export function dismissToast(key) {
  const item = visible.get(key);
  if (!item) return;
  clearTimeout(item.timer);
  item.node.remove();
  visible.delete(key);
}

export function toast(message, { tone = "good", key = Symbol() } = {}) {
  if (!message) return;
  if (visible.has(key)) dismissToast(key);
  if (visible.size >= 4) dismissToast(visible.keys().next().value);

  const node = document.createElement("div");
  node.className = `toast toast-${tone}`;
  const copy = document.createElement("span");
  copy.textContent = message;
  const close = document.createElement("button");
  close.type = "button";
  close.innerHTML = icon("x");
  close.setAttribute("aria-label", "Dismiss notification");
  close.addEventListener("click", () => dismissToast(key));
  node.append(copy, close);
  const item = { node, timer: undefined };
  visible.set(key, item);
  $("toasts").append(node);
  $(tone === "bad" ? "toast-error" : "toast-status").textContent = message;

  const resume = () => {
    if (tone === "bad" || node.matches(":hover, :focus-within")) return;
    clearTimeout(item.timer);
    item.timer = setTimeout(() => dismissToast(key), duration);
  };
  node.addEventListener("pointerenter", () => clearTimeout(item.timer));
  node.addEventListener("pointerleave", resume);
  node.addEventListener("focusin", () => clearTimeout(item.timer));
  node.addEventListener("focusout", () => setTimeout(resume, 0));
  resume();
}
