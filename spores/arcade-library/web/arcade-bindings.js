/*
 * Minimal platform bindings for the Soil/Mu Arcade Library surface.
 *
 * Filtering/search/state are server-rendered by Loam from the canonical
 * catalog. This tiny script only restores keyboard/controller focus across
 * same-origin navigations and provides the `/` search shortcut + Escape clear.
 */
(() => {
  'use strict';
  const STORE_KEY = 'arcade.library.focus.v1';
  const search = () => document.getElementById('arcade-search');
  const form = () => document.getElementById('arcade-search-form');

  function rememberFocus(id) {
    if (!id) return;
    try { sessionStorage.setItem(STORE_KEY, id); } catch (_) {}
  }

  function restoreFocus() {
    let id = null;
    try { id = sessionStorage.getItem(STORE_KEY); } catch (_) {}
    if (!id) return;
    const el = document.getElementById(id);
    if (el && el.offsetParent !== null && !el.disabled) {
      el.focus({ preventScroll: false });
      return;
    }
    // The focused control may disappear after clearing search/showing all;
    // restore to the active filter control or search input instead.
    const fallback = document.querySelector('.arcade-filter.is-active') || search();
    if (fallback && !fallback.disabled) fallback.focus({ preventScroll: false });
  }

  document.addEventListener('focusin', (event) => {
    const el = event.target;
    if (el && el.id && el.closest && el.closest('.arcade-shell')) {
      rememberFocus(el.id);
    }
  });

  function filterValue() {
    const current = form();
    const hidden = current && current.querySelector('input[name="filter"]');
    return hidden ? hidden.value : 'all';
  }

  function clearSearch() {
    const input = search();
    if (input) input.value = '';
    const filter = filterValue();
    window.location.assign(filter && filter !== 'all' ? '/?filter=' + encodeURIComponent(filter) : '/');
  }

  document.addEventListener('submit', (event) => {
    if (event.target !== form()) return;
    const input = search();
    const hidden = form()?.querySelector('input[name="filter"]');
    const query = input ? input.value.trim() : '';
    if (hidden && hidden.value === 'all') hidden.disabled = true;
    if (!query && hidden && (hidden.disabled || hidden.value === 'all')) {
      event.preventDefault();
      window.location.assign('/');
    }
  });

  document.addEventListener('keydown', (event) => {
    const target = event.target;
    const editing = target && (
      target.tagName === 'INPUT' ||
      target.tagName === 'TEXTAREA' ||
      target.tagName === 'SELECT' ||
      target.isContentEditable
    );
    if (event.key === '/' && !editing && !event.metaKey && !event.ctrlKey && !event.altKey) {
      const input = search();
      if (input) {
        event.preventDefault();
        input.focus();
        input.select();
      }
    } else if (event.key === 'Escape' && target === search() && target.value) {
      event.preventDefault();
      clearSearch();
    }
  });

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', restoreFocus, { once: true });
  } else {
    restoreFocus();
  }
})();
