<script lang="ts">
  import {
    activeVault,
    dismissRemovedNotice,
    fileTree,
    initVault,
    newFolder,
    newItemTargetDir,
    newNote,
    activeVaultOffline,
    hostedConnection,
    removedVaultNames,
    signInAgain,
    switchVault,
    vaultError,
    vaultLoading,
    vaultPath,
  } from "#lib/stores/vault.ts";
  import FileTree from "./FileTree.svelte";
  import RecentList from "./RecentList.svelte";
  import ContextMenu from "./ContextMenu.svelte";
  import SearchPanel from "./SearchPanel.svelte";
  import TagsPanel from "./TagsPanel.svelte";
  import SettingsMenu from "./SettingsMenu.svelte";
  import VaultSwitcher from "./VaultSwitcher.svelte";
  import {
    sidebarMode,
    searchFocusNonce,
    filesView,
    toggleFilesView,
    vaultSwitcherOpen,
  } from "#lib/stores/ui.ts";

  function showFiles(): void {
    sidebarMode.set("files");
  }

  function showSearch(): void {
    sidebarMode.set("search");
    searchFocusNonce.update((n) => n + 1);
  }

  function showTags(): void {
    sidebarMode.set("tags");
  }

  async function handleNewNote(): Promise<void> {
    try {
      await newNote(newItemTargetDir());
    } catch (e) {
      vaultError.set(String(e));
    }
  }

  async function handleNewFolder(): Promise<void> {
    try {
      await newFolder(newItemTargetDir());
    } catch (e) {
      vaultError.set(String(e));
    }
  }

  // Opens the vault switcher so the user picks a vault type (folder,
  // encrypted, TinyLord) instead of jumping straight to a folder picker.
  function handleOpenVault(): void {
    vaultSwitcherOpen.set(true);
  }

  async function retryOffline(): Promise<void> {
    const v = $activeVault;
    if (!v) return;
    try {
      await switchVault(v.id);
    } catch (e) {
      // Still offline: re-check statuses so the row/label stay accurate.
      await initVault();
      vaultError.set(String(e));
    }
  }
</script>

<aside class="sidebar">
  <VaultSwitcher />

  {#if $removedVaultNames.length > 0}
    <div class="notice" role="status">
      <span class="notice-text">
        {#if $removedVaultNames.length === 1}
          Removed vault “{$removedVaultNames[0]}” — folder no longer exists.
        {:else}
          Removed {$removedVaultNames.length} vaults — folders no longer exist.
        {/if}
      </span>
      <button
        type="button"
        class="notice-dismiss"
        aria-label="Dismiss"
        onclick={dismissRemovedNotice}
      >
        ✕
      </button>
    </div>
  {/if}

  {#if $hostedConnection !== "connected" && $activeVault?.kind === "tinylord"}
    <div class="reconnecting" role="status">
      <span class="reconnecting-dot" aria-hidden="true"></span>
      {#if $hostedConnection === "offline"}
        Offline — changes sync when the server is back
      {:else}
        Sync paused — the server rejected the saved password
        <button type="button" class="signin-link" onclick={signInAgain}>
          Sign in
        </button>
      {/if}
    </div>
  {/if}

  {#if $vaultPath}
    <div class="tabs" role="tablist" aria-label="Sidebar view">
      <button
        type="button"
        role="tab"
        class="tab"
        class:active={$sidebarMode === "files"}
        aria-selected={$sidebarMode === "files"}
        title="Files (Cmd+E)"
        onclick={showFiles}
      >
        <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true">
          <path
            d="M1.5 3.5a1 1 0 0 1 1-1h3l1.5 2h6.5a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1v-9z"
            fill="none"
            stroke="currentColor"
            stroke-width="1.3"
            stroke-linejoin="round"
          />
        </svg>
        <span>Files</span>
      </button>
      <button
        type="button"
        role="tab"
        class="tab"
        class:active={$sidebarMode === "search"}
        aria-selected={$sidebarMode === "search"}
        title="Search (Cmd+Shift+F)"
        onclick={showSearch}
      >
        <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true">
          <circle
            cx="7"
            cy="7"
            r="4.5"
            fill="none"
            stroke="currentColor"
            stroke-width="1.3"
          />
          <path
            d="M10.5 10.5L14 14"
            fill="none"
            stroke="currentColor"
            stroke-width="1.3"
            stroke-linecap="round"
          />
        </svg>
        <span>Search</span>
      </button>
      <button
        type="button"
        role="tab"
        class="tab"
        class:active={$sidebarMode === "tags"}
        aria-selected={$sidebarMode === "tags"}
        title="Tags"
        onclick={showTags}
      >
        <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true">
          <path
            d="M2.5 2.5h4.2a1 1 0 0 1 .7.3l6 6a1 1 0 0 1 0 1.4l-3.5 3.5a1 1 0 0 1-1.4 0l-6-6a1 1 0 0 1-.3-.7V3.5a1 1 0 0 1 1-1z"
            fill="none"
            stroke="currentColor"
            stroke-width="1.3"
            stroke-linejoin="round"
          />
          <circle cx="5.2" cy="5.2" r="1.05" fill="currentColor" />
        </svg>
        <span>Tags</span>
      </button>
    </div>
  {/if}

  <nav class="notes">
    {#if $vaultPath && $sidebarMode === "search"}
      <SearchPanel />
    {:else if $vaultPath && $sidebarMode === "tags"}
      <TagsPanel />
    {:else}
    <div class="section-header">
      <span class="section-label">Notes</span>
      {#if $vaultPath}
        <div class="toolbar">
          <button
            type="button"
            class="tool-btn"
            class:active={$filesView === "recent"}
            title={$filesView === "recent" ? "Folder tree" : "Sort by recent"}
            aria-label={$filesView === "recent" ? "Folder tree" : "Sort by recent"}
            aria-pressed={$filesView === "recent"}
            onclick={toggleFilesView}
          >
            <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
              <circle
                cx="8"
                cy="8"
                r="6"
                fill="none"
                stroke="currentColor"
                stroke-width="1.3"
              />
              <path
                d="M8 4.5V8l2.5 1.5"
                fill="none"
                stroke="currentColor"
                stroke-width="1.3"
                stroke-linecap="round"
                stroke-linejoin="round"
              />
            </svg>
          </button>
          <button
            type="button"
            class="tool-btn"
            title="New note"
            aria-label="New note"
            onclick={handleNewNote}
          >
            <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
              <path
                d="M9.5 1.5H4a1 1 0 0 0-1 1v11a1 1 0 0 0 1 1h8a1 1 0 0 0 1-1V5m-3.5-3.5L13 5m-3.5-3.5V4a1 1 0 0 0 1 1H13"
                fill="none"
                stroke="currentColor"
                stroke-width="1.3"
                stroke-linecap="round"
                stroke-linejoin="round"
              />
              <path
                d="M8 7.5v4M6 9.5h4"
                fill="none"
                stroke="currentColor"
                stroke-width="1.3"
                stroke-linecap="round"
              />
            </svg>
          </button>
          <button
            type="button"
            class="tool-btn"
            title="New folder"
            aria-label="New folder"
            onclick={handleNewFolder}
          >
            <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
              <path
                d="M1.5 3.5a1 1 0 0 1 1-1h3l1.5 2h6.5a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1v-9z"
                fill="none"
                stroke="currentColor"
                stroke-width="1.3"
                stroke-linecap="round"
                stroke-linejoin="round"
              />
              <path
                d="M8 7.5v3.5M6.25 9.25h3.5"
                fill="none"
                stroke="currentColor"
                stroke-width="1.3"
                stroke-linecap="round"
              />
            </svg>
          </button>
        </div>
      {/if}
    </div>

    {#if $vaultLoading}
      <div class="empty-tree">Loading…</div>
    {:else if $activeVaultOffline && $activeVault}
      <div class="empty-tree">
        <p>
          Vault “{$activeVault.name}” is offline — is the drive connected?
        </p>
        <button type="button" class="open-vault-btn" onclick={retryOffline}>
          Retry
        </button>
      </div>
    {:else if !$vaultPath}
      <div class="empty-tree">
        <p>Open a vault to get started</p>
        <button type="button" class="open-vault-btn" onclick={handleOpenVault}>
          Open Vault
        </button>
      </div>
    {:else if $filesView === "recent"}
      <RecentList />
    {:else if $fileTree}
      {#if $fileTree.children.length === 0}
        <div class="empty-tree">No notes yet</div>
      {:else}
        <FileTree nodes={$fileTree.children} />
      {/if}
    {/if}
    {/if}

    {#if $vaultError}
      <div class="error" role="alert">{$vaultError}</div>
    {/if}
  </nav>

  <div class="footer">
    <SettingsMenu />
  </div>
</aside>

<ContextMenu />

<style>
  .sidebar {
    width: 250px;
    min-width: 250px;
    height: 100%;
    display: flex;
    flex-direction: column;
    background-color: var(--bg-sidebar);
    border-right: 1px solid var(--border);
  }

  .notice {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    margin: 8px;
    padding: 8px 10px;
    border: 1px solid var(--border);
    border-radius: 6px;
    background-color: var(--bg-panel);
    font-size: 12px;
    color: var(--text-muted);
  }

  .notice-text {
    flex: 1;
    line-height: 1.4;
  }

  .notice-dismiss {
    flex-shrink: 0;
    border: none;
    background: transparent;
    color: var(--text-muted);
    font-size: 12px;
    cursor: pointer;
    padding: 0 2px;
  }

  .notice-dismiss:hover {
    color: var(--text);
  }

  /* Subtle sync banner for a hosted (tinylord) vault: offline (retrying) or
     waiting for the user to sign in again. Notes stay usable either way. */
  .reconnecting {
    display: flex;
    align-items: center;
    gap: 7px;
    margin: 6px 8px 0;
    padding: 5px 10px;
    border: 1px solid var(--border);
    border-radius: 6px;
    background-color: var(--bg-panel);
    font-size: 11px;
    color: var(--text-muted);
  }

  .signin-link {
    margin-left: auto;
    padding: 0;
    border: none;
    background: none;
    font: inherit;
    color: var(--accent);
    cursor: pointer;
  }

  .reconnecting-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background-color: #d9a441;
    animation: reconnect-pulse 1.2s ease-in-out infinite;
  }

  @keyframes reconnect-pulse {
    0%,
    100% {
      opacity: 1;
    }
    50% {
      opacity: 0.3;
    }
  }

  .tabs {
    display: flex;
    gap: 2px;
    padding: 6px 8px 0;
    border-bottom: 1px solid var(--border);
  }

  .tab {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    flex: 1;
    padding: 7px 8px;
    border: none;
    border-bottom: 2px solid transparent;
    margin-bottom: -1px;
    background: transparent;
    color: var(--text-muted);
    font-family: var(--font-ui);
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
  }

  .tab:hover {
    color: var(--text);
  }

  .tab.active {
    color: var(--accent);
    border-bottom-color: var(--accent);
  }

  .notes {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 12px 8px;
  }

  .section-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 4px 8px;
  }

  .section-label {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-muted);
  }

  .toolbar {
    display: flex;
    gap: 2px;
  }

  .tool-btn {
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 3px;
    border: none;
    border-radius: 4px;
    background: transparent;
    color: var(--text-muted);
    cursor: pointer;
  }

  .tool-btn:hover {
    background-color: var(--hover);
    color: var(--accent);
  }

  .tool-btn.active {
    color: var(--accent);
    background-color: var(--hover);
  }

  .empty-tree {
    margin-top: 8px;
    padding: 12px 8px;
    font-size: 13px;
    color: var(--text-muted);
    font-style: italic;
  }

  .empty-tree p {
    margin: 0 0 10px;
  }

  .open-vault-btn {
    padding: 6px 12px;
    border: none;
    border-radius: 6px;
    background-color: var(--accent);
    color: var(--accent-contrast);
    font-size: 13px;
    font-weight: 500;
    font-family: var(--font-ui);
    font-style: normal;
    cursor: pointer;
  }

  .open-vault-btn:hover {
    background-color: var(--accent-hover);
  }

  .error {
    margin: 8px;
    padding: 8px;
    border: 1px solid var(--danger);
    border-radius: 6px;
    font-size: 12px;
    color: var(--danger);
    word-break: break-word;
  }

  .footer {
    border-top: 1px solid var(--border);
    padding: 8px;
  }
</style>
