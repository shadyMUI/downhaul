/* Page behaviour: the glass bar flips with the section under it, and the
 * download tabs. */
(() => {
  // Small glass elements flip between light and dark with their backdrop.
  const nav = document.querySelector(".nav");
  const sections = [...document.querySelectorAll("[data-backdrop]")];
  function tone() {
    const probe = nav.getBoundingClientRect();
    const middle = probe.top + probe.height / 2;
    const under = sections.find((section) => {
      const box = section.getBoundingClientRect();
      return box.top <= middle && box.bottom >= middle;
    });
    const next = under?.dataset.backdrop === "light" ? "light" : "dark";
    if (nav.dataset.tone !== next) nav.dataset.tone = next;
  }
  addEventListener("scroll", tone, { passive: true });
  addEventListener("resize", tone);
  tone();

  // Download tabs with a sliding glass lens.
  const segmented = document.querySelector(".segmented");
  const tabs = [...segmented.querySelectorAll('[role="tab"]')];
  let settle = 0;
  function select(index, focus = false) {
    tabs.forEach((tab, i) => {
      const active = i === index;
      tab.setAttribute("aria-selected", String(active));
      tab.tabIndex = active ? 0 : -1;
      document.getElementById(tab.getAttribute("aria-controls")).hidden = !active;
      if (active && focus) tab.focus();
    });
    if (segmented.dataset.active !== String(index)) {
      segmented.dataset.active = String(index);
      segmented.classList.add("is-moving");
      clearTimeout(settle);
      settle = setTimeout(() => segmented.classList.remove("is-moving"), 200);
    }
  }
  tabs.forEach((tab, i) => {
    tab.addEventListener("click", () => select(i));
    tab.addEventListener("keydown", (event) => {
      if (event.key === "ArrowRight" || event.key === "ArrowLeft") {
        event.preventDefault();
        select((i + (event.key === "ArrowRight" ? 1 : tabs.length - 1)) % tabs.length, true);
      }
    });
  });

  // Phones get the Android tab first.
  select(/Android/i.test(navigator.userAgent) ? 1 : 0);
})();
