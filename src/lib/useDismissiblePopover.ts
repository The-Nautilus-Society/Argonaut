import { useEffect, useRef, useState } from "react";

export function useDismissiblePopover(closeOnScroll = false) {
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const away = (e: MouseEvent) => !box.current?.contains(e.target as Node) && setOpen(false);
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    const scroll = (e: Event) => {
      if (!(e.target instanceof Node) || !box.current?.contains(e.target)) setOpen(false);
    };
    if (closeOnScroll) document.addEventListener("scroll", scroll, true);
    document.addEventListener("mousedown", away);
    document.addEventListener("keydown", esc);
    return () => {
      if (closeOnScroll) document.removeEventListener("scroll", scroll, true);
      document.removeEventListener("mousedown", away);
      document.removeEventListener("keydown", esc);
    };
  }, [open, closeOnScroll]);
  return { open, setOpen, box };
}
