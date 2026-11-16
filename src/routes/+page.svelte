<script lang="ts">
  import { onMount } from "svelte";
  import { get } from "svelte/store";
  import { invoke } from "@tauri-apps/api/core";
  import { pushState } from "$app/navigation";
  import { page } from "$app/state";
  import Sidebar from "#lib/components/Sidebar.svelte";
  import EditorPane from "#lib/components/EditorPane.svelte";
  import QuickSwitcher from "#lib/components/QuickSwitcher.svelte";
  import ChatSidebar from "#lib/components/ChatSidebar.svelte";
  import {
    initVault,
    newNote,
    refreshTree,
    selected,
    vaultError,
    vaultPath,
  } from "#lib/stores/vault.ts";
  import { initIndexEvents } from "#lib/stores/indexEvents.ts";
  import { initAiOpenNote } from "#lib/stores/chat.ts";
  import {
    chatOpen,
    mobileShowList,
    quickSwitcherOpen,
    searchFocusNonce,
    sidebarMode,
    toggleChat,
  } from "#lib/stores/ui.ts";

  onMount(() => {
    initVault();
    initIndexEvents();
    initAiOpenNote();
    window.addEventListener("keydown", onKeydown);
    // Back in the foreground: a synced (TinyLord) vault reconnects right away
    // instead of waiting to notice its connection died while asleep.
    const onVisible = () => {
      if (document.visibilityState === "visible") {
        invoke("resume_vault").catch(() => {});
        importShared();
      }
    };
    // Text shared from other apps (Android share sheet) waits in a queue
    // until a vault is open; pick it up whenever one opens.
    const unsubVault = vaultPath.subscribe((p) => {
      if (p) importShared();
    });
    document.addEventListener("visibilitychange", onVisible);
    // Phone layout: opening a note (from any list) switches to the editor,
    // behind a history entry so Android's back gesture returns to the list.
    const unsubSel = selected.subscribe((s) => {
      if (s && !s.isDir) mobileShowList.set(false);
    });
    const unsubList = mobileShowList.subscribe((show) => {
      if (!show && !page.state.note) pushState("", { ...page.state, note: true });
      else if (show && page.state.note) history.back();
    });
    // Same for the full-screen phone assistant: back closes it.
    // A phone always starts on the list (no history entry yet to close it with).
    if (isPhone()) chatOpen.set(false);
    const unsubChat = chatOpen.subscribe((open) => {
      if (!isPhone()) return;
      if (open && !page.state.chat) pushState("", { ...page.state, chat: true });
      else if (!open && page.state.chat) history.back();
    });
    return () => {
      unsubSel();
      unsubList();
      unsubChat();
      unsubVault();
      document.removeEventListener("visibilitychange", onVisible);
      window.removeEventListener("keydown", onKeydown);
    };
  });

  /** Turns queued shared text into notes and opens the last one. */
  async function importShared(): Promise<void> {
    try {
      const created = await invoke<string[]>("import_shared");
      if (created.length === 0) return;
      await refreshTree();
      selected.set({ path: created[created.length - 1], isDir: false });
    } catch (e) {
      vaultError.set(String(e));
    }
  }

  const isPhone = () => window.matchMedia("(max-width: 700px)").matches;

  // History is the source of truth on a phone: back popped the note entry →
  // show the list; popped (or re-entered) the chat entry → close (or open) it.
  $effect(() => {
    if (!page.state.note) mobileShowList.set(true);
    if (isPhone()) chatOpen.set(!!page.state.chat);
  });

  // Single global shortcut handler. Uses metaKey (macOS) or ctrlKey (portable).
  function onKeydown(event: KeyboardEvent): void {
    const mod = event.metaKey || event.ctrlKey;
    if (!mod) return;
    // While the quick switcher is open it owns the keyboard.
    if (get(quickSwitcherOpen)) return;

    const key = event.key.toLowerCase();
    if (key === "a" && event.shiftKey) {
      // Cmd/Ctrl+Shift+A toggles the AI assistant panel.
      event.preventDefault();
      toggleChat();
    } else if (key === "p" || key === "o") {
      event.preventDefault();
      quickSwitcherOpen.set(true);
    } else if (key === "f" && event.shiftKey) {
      event.preventDefault();
      sidebarMode.set("search");
      searchFocusNonce.update((n) => n + 1);
    } else if (key === "e" && !event.shiftKey) {
      event.preventDefault();
      sidebarMode.set("files");
    } else if (key === "n" && !event.shiftKey) {
      event.preventDefault();
      if (!get(vaultPath)) return;
      sidebarMode.set("files");
      newNote("").catch((e) => vaultError.set(String(e)));
    }
  }
</script>

<div class="app-shell" class:show-list={$mobileShowList}>
  <Sidebar />
  <EditorPane />
  <ChatSidebar />
</div>

<QuickSwitcher />

<style>
  .app-shell {
    display: flex;
    width: 100vw;
    height: 100vh;
    height: 100dvh;
    overflow: hidden;
  }

  /* Phone layout: one pane at a time (see mobileShowList). */
  @media (max-width: 700px) {
    .app-shell.show-list > :global(.editor-pane),
    .app-shell:not(.show-list) > :global(.sidebar) {
      display: none;
    }
    .app-shell > :global(.sidebar) {
      width: 100%;
      min-width: 0;
      border-right: none;
    }
  }
</style>
