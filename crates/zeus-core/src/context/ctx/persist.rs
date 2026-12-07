use super::super::{
   AddressBookHandle, ClientManager, CurrencyDB, NftDB, PoolManagerHandle, ZeusCtx,
   price_manager::PriceManagerHandle, tx::TxDBHandle,
};
use super::{bundler_url_dir, pool_data_dir};
use crate::platform::TimeStamp;
use crate::{
   Vault, WalletInfo, WalletState,
   agent::{AgentAuditLog, AgentProfileStore},
   persisted::{self, PersistedFile},
   types::*,
};
use anyhow::anyhow;
use ncrypt_me::Argon2;
use std::collections::{HashMap, HashSet};

/// One writer for the two agent files, whichever thread it runs on.
///
/// The grant document and the audit ring are separate files with the same rule: a save reads the store
/// inside the lock, because two saves that each read before either writes can land out of order and the
/// older one last — a revoked credential switched back on for the profiles, and for the audit a write
/// that rolls `meta.next` past the rows the other save was carrying, which a ring that has since
/// dropped them can never offer again. They share the lock because the frame's flush and the shutdown's
/// save can be asked for at the same moment; either write is short, and one lock is one thing to reason
/// about.
static AGENT_SAVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn agent_save_lock() -> std::sync::MutexGuard<'static, ()> {
   AGENT_SAVE.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// `write_private` only tightens mode on the next save. Existing `0644` files
/// from older builds stay world-readable until then — fix them at startup.
pub(super) fn tighten_existing_secret_files() {
   let paths = [
      Vault::dir().ok(),
      WalletState::dir().ok(),
      TxDBHandle::dir().ok(),
      CurrencyDB::dir().ok(),
      AddressBookHandle::dir().ok(),
      pool_data_dir().ok(),
      ClientManager::dir().ok(),
      bundler_url_dir().ok(),
      PriceManagerHandle::dir().ok(),
      persisted::file_path(PersistedFile::Security).ok(),
      persisted::file_path(PersistedFile::AgentProfiles).ok(),
      persisted::file_path(PersistedFile::AgentAudit).ok(),
      persisted::file_path(PersistedFile::Connector).ok(),
   ];

   for path in paths.into_iter().flatten() {
      if !path.exists() {
         continue;
      }
      if let Err(e) = crate::platform::fs::restrict_file_to_owner(&path) {
         tracing::warn!("Failed to restrict {}: {e}", path.display());
      }
   }
}

impl ZeusCtx {
   /// Encrypt and save the vault (Argon2 — wallets + AEAD keys only).
   ///
   /// If `new_vault` is None, the current vault will be encrypted
   ///
   /// If `new_params` is None, the current [Argon2] params will be used
   pub fn encrypt_and_save_vault(
      &self,
      new_vault: Option<Vault>,
      new_params: Option<Argon2>,
   ) -> Result<(), anyhow::Error> {
      if self.save_vault_in_progress() {
         return Err(anyhow!(
            "The vault is still saving. Try again in a moment."
         ));
      }

      self.write(|ctx| ctx.save_vault_in_progress = true);

      // Wallet mutations pass `new_vault` that may lack AEAD keys — merge from live.
      // Snapshot under a short vault lock; Argon2 encrypt must not hold it.
      let vault = match new_vault {
         Some(mut vault) => {
            self.read_vault(|live| vault.persisted_state_from(live));
            vault
         }
         None => self.clone_vault(),
      };

      let encrypted_data = match vault.encrypt(new_params) {
         Ok(data) => data,
         Err(e) => {
            self.write(|ctx| ctx.save_vault_in_progress = false);
            return Err(e);
         }
      };

      if let Err(e) = vault.save(None, encrypted_data) {
         self.write(|ctx| ctx.save_vault_in_progress = false);
         return Err(e);
      }

      self.write(|ctx| ctx.save_vault_in_progress = false);
      Ok(())
   }

   pub fn save_wallet_state(&self) -> Result<(), anyhow::Error> {
      if self.save_wallet_state_in_progress() {
         return Err(anyhow!(
            "Saving wallet state in progress, try again later"
         ));
      }

      self.write(|ctx| {
         ctx.save_wallet_state_in_progress = true;
      });

      let key = self.read_vault(|vault| vault.wallet_state_key())?;
      let state = self.wallet_state();

      let res = state.encrypt_and_save(&key);

      self.write(|ctx| {
         ctx.save_wallet_state_in_progress = false;
      });

      res
   }

   pub fn save_vault_in_progress(&self) -> bool {
      self.read(|ctx| ctx.save_vault_in_progress)
   }

   pub fn save_wallet_state_in_progress(&self) -> bool {
      self.read(|ctx| ctx.save_wallet_state_in_progress)
   }

   /// Load `data/security.data` with the vault-held key.
   ///
   /// The file is optional: a missing file falls back to the defaults. Returns an error only when
   /// the vault has no `wallet_state_key` (i.e. it was not unlocked).
   ///
   /// A file that is there and does *not* read is a different matter, and is not treated as a
   /// missing one: `autolock` is a security choice, so running on the defaults is a weaker policy
   /// than the user picked, and sealing those defaults back would destroy the choice for good. The
   /// defaults are used for this session, the file is left exactly as it is (see
   /// [`Self::save_security_settings`]), and `security.load_failed` carries the failure to the UI.
   pub fn load_security_settings(&self) -> Result<(), anyhow::Error> {
      let key = self.read_vault(|vault| vault.wallet_state_key())?;
      let present = persisted::file_path(PersistedFile::Security).is_ok_and(|p| p.exists());
      let read = SecuritySettings::load_from_file(&key);

      if present && let Err(e) = &read {
         tracing::error!("Failed to load security settings, leaving the file untouched: {e:?}");
      }

      let settings = SecuritySettings::from_read(read, present);
      self.write(|ctx| ctx.security = settings);
      Ok(())
   }

   /// Seal and write `data/security.data` with the vault-held key.
   ///
   /// Refuses while `security.load_failed` is set: the settings in memory are the defaults, and
   /// sealing them over a file that did not read would replace the user's choice with them. A
   /// deliberate change in the security UI clears the flag and then saves.
   pub fn save_security_settings(&self) -> Result<(), anyhow::Error> {
      let key = self.read_vault(|vault| vault.wallet_state_key())?;
      let settings = self.read(|ctx| ctx.security.clone());

      if settings.load_failed {
         return Err(anyhow!(
            "Refusing to overwrite {}: it could not be read, so these settings are the defaults",
            persisted::file_path(PersistedFile::Security)
               .map(|p| p.display().to_string())
               .unwrap_or_else(|_| "security.data".to_string())
         ));
      }

      persisted::ensure_data_dir()?;
      settings.save(&key)
   }

   pub fn save_currency_db(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error saving CurrencyDB: {:?}", e);
            return;
         }
      };
      let db = self.read(|ctx| ctx.currency_db.clone());
      match db.save(&key) {
         Ok(_) => tracing::trace!("CurrencyDB saved"),
         Err(e) => tracing::error!("Error saving CurrencyDB: {:?}", e),
      }
   }

   /// Load sealed `tokens.data` into the live context (no-op if the file is missing).
   pub fn load_currency_db(&self) {
      match CurrencyDB::exists() {
         Ok(true) => {}
         Ok(false) => {
            tracing::warn!("Token data file missing, skipping load");
            return;
         }
         Err(e) => {
            tracing::error!("Error checking CurrencyDB: {:?}", e);
            return;
         }
      }

      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading CurrencyDB: {:?}", e);
            return;
         }
      };

      match CurrencyDB::load_from_file(&key) {
         Ok(db) => self.write(|ctx| ctx.currency_db = db),
         Err(e) => tracing::error!("Error loading CurrencyDB: {:?}", e),
      }
   }

   pub fn save_nft_db(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error saving NftDB: {:?}", e);
            return;
         }
      };
      let db = self.read(|ctx| ctx.nft_db.clone());
      match db.save(&key) {
         Ok(_) => tracing::trace!("NftDB saved"),
         Err(e) => tracing::error!("Error saving NftDB: {:?}", e),
      }
   }

   /// Load sealed `nft_db.data` into the live context (no-op if the file is missing).
   pub fn load_nft_db(&self) {
      match NftDB::exists() {
         Ok(true) => {}
         Ok(false) => {
            tracing::warn!("NFT data file missing, skipping load");
            return;
         }
         Err(e) => {
            tracing::error!("Error checking NftDB: {:?}", e);
            return;
         }
      }

      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading NftDB: {:?}", e);
            return;
         }
      };

      match NftDB::load_from_file(&key) {
         Ok(db) => self.write(|ctx| ctx.nft_db = db),
         Err(e) => tracing::error!("Error loading NftDB: {:?}", e),
      }
   }

   pub fn save_address_book(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(_) => return,
      };
      let book = self.address_book();
      match book.save(&key) {
         Ok(_) => tracing::trace!("AddressBook saved"),
         Err(e) => tracing::error!("Error saving AddressBook: {:?}", e),
      }
   }

   /// Load `address_book.data`, or create it from well-known contracts, wallets, and contacts.
   ///
   /// Call after vault unlock (wallets + contacts + currency db are available).
   pub fn load_or_create_address_book(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading AddressBook: {:?}", e);
            return;
         }
      };

      let book = self.address_book();
      match AddressBookHandle::exists() {
         Ok(true) => match AddressBookHandle::load_from_file(&key) {
            Ok(loaded) => book.replace_from(&loaded),
            Err(e) => tracing::error!("Error loading AddressBook: {:?}", e),
         },
         Ok(false) => {}
         Err(e) => {
            tracing::error!("Error checking AddressBook: {:?}", e);
            return;
         }
      }

      book.seed_well_known();
      let wallets = self.get_all_wallets_info();
      book.seed_wallets(&wallets);
      let contacts = self.contacts();
      book.seed_contacts(&contacts);

      if let Err(e) = book.save(&key) {
         tracing::error!("Error saving AddressBook: {:?}", e);
      }
   }

   /// Load `data/agent_profiles.data` into the live store.
   ///
   /// Authoritative, not additive: after an import the file is whatever the archive carried, and a
   /// profile the archive does not have must not keep running on the grants it held in the old install.
   /// A missing file is a first run — the store becomes empty, and the defaults are the answer.
   pub fn load_agent_profiles(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading agent profiles: {e:?}");
            return;
         }
      };

      let store = self.agent_profiles();
      let present = AgentProfileStore::dir().is_ok_and(|path| path.exists());

      match AgentProfileStore::load_from_file(&key) {
         Ok(loaded) => store.replace_from(&loaded),
         // A missing file is a first run (or an archive without one): empty is the answer, not
         // whatever the previous data directory left in memory.
         Err(_) if !present => store.replace_from(&AgentProfileStore::default()),
         Err(e) => {
            // A file that is there and did not read holds the user's real grants: the store in memory
            // is a default, so a later save must refuse rather than seal the default over them.
            tracing::error!("Failed to load agent profiles, leaving the file untouched: {e:?}");

            // The store is emptied before the block is set: whatever the previous vault left here
            // authenticates against the vault that is open now, and this file did not vouch for it.
            store.replace_from(&AgentProfileStore::default());
            store.block_saves(e.to_string());
         }
      }

      // A deleted wallet's grant must not be inherited by a wallet derived at the same address later:
      // deriving a wallet is adding one, not restoring a permission. Both callers have the wallet cache
      // built by this point, which is what makes this set authoritative.
      let wallets: HashSet<_> =
         self.get_all_wallets_info().into_iter().map(|wallet| wallet.address).collect();

      // This prune is a writer of the same document as [`Self::save_agent_profiles`], so it takes the same
      // lock: an import's prune and a Settings edit's save can be asked for at the same moment, and the one
      // that read the older store would otherwise land last and undo the newer grant. The lock is released
      // here rather than held across the load above, because a caller that loads and then saves must not
      // nest it.
      let _saving = agent_save_lock();

      if store.retain_wallets(&wallets) > 0
         && let Err(e) = store.save(&key)
      {
         tracing::error!("Error saving pruned agent profiles: {e:?}");
      }
   }

   /// Seal and write `data/agent_profiles.data` with the vault-held key.
   ///
   /// Refuses while the store's saves are blocked, so a failed load never becomes a silent wipe.
   pub fn save_agent_profiles(&self) -> Result<(), anyhow::Error> {
      // The vault key is read before the save lock: the lock orders the store's writers, and the vault
      // is another lock altogether. Taking the two in one order here and the other in
      // `load_agent_profiles` is an inversion waiting for a Settings edit to land while a load runs.
      let key = self.read_vault(|vault| vault.wallet_state_key())?;

      // One save at a time, and the store read inside the lock: two edits made in one pass queue two
      // saves, each reading whatever the store holds when it runs. Without the lock the one that read the
      // older store can land last and undo the newer edit — a revoked credential switched back on, which
      // is exactly the thing this file is written to prevent.
      let _saving = agent_save_lock();
      let store = self.agent_profiles();
      store.save(&key)
   }

   /// Load `data/agent_audit.data` into the live log.
   ///
   /// Authoritative for the same reason the grant document is: after an import the file is whatever the
   /// archive carried, and an entry it does not have must not keep claiming it happened here. A missing
   /// file is a first run — an empty log is the answer, not whatever a previous run left in memory.
   pub fn load_agent_audit(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading the agent audit log: {e:?}");
            return;
         }
      };

      let log = self.agent_audit();

      match AgentAuditLog::load_from_file(&key) {
         Ok(loaded) => log.replace_from(&loaded),
         Err(e) => {
            // A file that did not read holds what agents have done; the log in memory is empty, so a
            // later save must refuse rather than write the empty one over it.
            tracing::error!(
               "Failed to load the agent audit log, leaving the file untouched: {e:?}"
            );
            log.block_saves(e.to_string());
         }
      }
   }

   /// Write `data/agent_audit.data` with the vault-held key.
   ///
   /// The only writer: the app calls it on a timer while the ring is dirty and once more when it shuts
   /// down. A save writes only the rows the file lacks, so a periodic flush does not rewrite the whole log.
   /// Refuses while the log's saves are blocked, so a failed load never becomes a silent wipe.
   ///
   /// Serialised with the grant document's save, because the timer and the shutdown can ask for this at
   /// the same moment: two redb handles on one file race, the loser fails to open it, and the rows it was
   /// carrying are gone — the save that won has already rolled `meta.next` past them.
   pub fn save_agent_audit(&self) -> Result<(), anyhow::Error> {
      // Same order as the profile save: the key first, then the save lock, so the lock never has to wait
      // on the vault while another path waits on it.
      let key = self.read_vault(|vault| vault.wallet_state_key())?;

      let _saving = agent_save_lock();
      self.agent_audit().save(&key)
   }

   pub fn save_client_manager(&self) {
      match self.try_save_client_manager() {
         Ok(_) => tracing::trace!("ClientManager saved"),
         Err(e) => tracing::error!("Error saving ClientManager: {:?}", e),
      }
   }

   /// Write `providers.data` and `client_settings.json`, keeping the first error.
   ///
   /// Both files are attempted whatever the other did, as the frame's own save has always done. A caller
   /// that is not a frame needs the result: a refused write is reported, not left in the log.
   pub fn try_save_client_manager(&self) -> Result<(), anyhow::Error> {
      let key = self.read_vault(|vault| vault.wallet_state_key())?;
      let client = self.get_client_manager();

      let providers = client.save_to_file(&key);
      let settings = client.save_settings();

      providers.and(settings)
   }

   /// Load sealed `providers.data` into the live client (no-op if the file is missing).
   pub fn load_client_manager(&self) {
      let client = self.get_client_manager();
      client.load_settings();

      match ClientManager::exists() {
         Ok(true) => {}
         Ok(false) => {
            tracing::warn!("ClientManager file missing, skipping load");
            return;
         }
         Err(e) => {
            tracing::error!("Error checking ClientManager: {:?}", e);
            return;
         }
      }

      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading ClientManager: {:?}", e);
            return;
         }
      };

      if let Err(e) = client.load_from_file(&key) {
         tracing::error!("Error loading ClientManager: {:?}", e);
      }
   }

   pub fn save_pool_manager(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error saving Pool Manager: {:?}", e);
            return;
         }
      };
      let manager = self.pool_manager();
      match manager.save_to_file(&key) {
         Ok(_) => {}
         Err(e) => tracing::error!("Error saving Pool Manager: {:?}", e),
      }
   }

   /// Load sealed `pool_data.data` into the live handle (no-op if the file is missing).
   pub fn load_pool_manager(&self) {
      match PoolManagerHandle::exists() {
         Ok(true) => {}
         Ok(false) => {
            tracing::warn!("Pool Manager file missing, skipping load");
            return;
         }
         Err(e) => {
            tracing::error!("Error checking Pool Manager: {:?}", e);
            return;
         }
      }

      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading Pool Manager: {:?}", e);
            return;
         }
      };

      let manager = self.pool_manager();
      let tokens = self.read(|ctx| ctx.currency_db.clone());
      if let Err(e) = manager.load_from_file(&key, &tokens) {
         tracing::error!("Error loading Pool Manager: {:?}", e);
      }
   }

   /// After an import has written `data/`, drop the live vault/state and load
   /// the imported files. `vault` is already unlocked by [`crate::data_import::import_data_from_zip`].
   pub fn reload_from_data_dir(
      &self,
      mut vault: Vault,
   ) -> Result<(WalletInfo, Argon2), anyhow::Error> {
      let info = vault.encrypted_info()?;
      vault.ensure_wallet_state_key()?;
      let key = vault.wallet_state_key()?;
      let (wallet_state, _) = WalletState::load_or_migrate(&key, None)?;
      let master_wallet = vault.get_master_wallet();

      let mut new_wallet_info_map = HashMap::new();
      let mut new_wallet_info_ordered = Vec::new();

      for wallet in vault.all_wallets_owned() {
         let info = WalletInfo::from_wallet(&wallet, true);
         new_wallet_info_map.insert(wallet.address(), info.clone());
         new_wallet_info_ordered.push(info);
      }

      let new_wallet_info_cache =
         WalletInfoCache::new(new_wallet_info_map, new_wallet_info_ordered);

      let master_info = new_wallet_info_cache
         .get(&master_wallet.address())
         .cloned()
         .unwrap_or_else(|| WalletInfo::from_wallet(&master_wallet, true));

      self.write_vault(|old| {
         old.erase();
      });
      self.set_vault(vault);
      self.set_wallet_state(wallet_state);
      self.load_tx_db();
      self.load_security_settings()?;

      // The bundler URL is a preference, not part of the state the import just replaced: a file this
      // key cannot open leaves the shipped default in memory (the same answer the unlock path gives)
      // rather than aborting a reload whose vault, wallet state and cache are already swapped.
      if let Err(e) = self.load_bundler_url() {
         tracing::error!("Failed to load the bundler URL after the import: {e:?}");
         self.write(|ctx| ctx.bundler_url = BundlerUrl::default());
      }

      self.address_book().replace_from(&AddressBookHandle::default());
      self.ens_cache().clear();

      let now = TimeStamp::now_as_millis().unwrap_or_default().timestamp();

      self.write(|ctx| {
         ctx.currency_db = CurrencyDB::default();
         ctx.nft_db = NftDB::default();
         ctx.delegated_wallets = DelegatedWallets::new();
         ctx.railgun_provider.clear();
         ctx.railgun_status = RailgunStatus::new();
         ctx.railgun_resync_attempts.clear();
         ctx.wallet_info_cache = new_wallet_info_cache;
         ctx.current_wallet = master_info.clone();
         ctx.security.argon_params = info.argon2.clone();
         ctx.locked = false;
         ctx.last_activity_ms = now;
         ctx.last_autolock_notice_ms = now;
         ctx.autolock_notice_shown = false;
         ctx.vault_exists = true;
         ctx.vault_unlocked = true;
         ctx.eth_calls.clear();
         ctx.estimate_gas.clear();
         ctx.codes.clear();
         ctx.storage.clear();
         ctx.transactions.clear();
         ctx.receipts.clear();
         ctx.blocks_by_hash.clear();
         ctx.blocks_by_number.clear();
         ctx.tx_counts.clear();
      });

      let defaults = ClientManager::default();
      self.get_client_manager().write(|map| {
         defaults.read(|d| *map = d.clone());
      });
      // Every endpoint set was replaced, so a fork learned from the node that used to answer for a
      // chain is no longer that chain's answer.
      self.get_client_manager().forget_node_forks();

      let fresh_pools = PoolManagerHandle::default();
      self.pool_manager().write(|manager| {
         fresh_pools.read(|fresh| *manager = fresh.clone());
      });

      let fresh_prices = PriceManagerHandle::new();
      self.price_manager().write(|manager| {
         fresh_prices.read(|fresh| *manager = fresh.clone());
      });

      match DisabledChains::load_from_file() {
         Ok(chains) => self.write(|ctx| ctx.disabled_chains = chains),
         Err(_) => self.write(|ctx| ctx.disabled_chains = DisabledChains::default()),
      }
      match RailgunConfig::load_from_file() {
         Ok(config) => self.write(|ctx| ctx.railgun_config = config),
         Err(_) => self.write(|ctx| ctx.railgun_config = RailgunConfig::default()),
      }
      match MiscConfig::load_from_file() {
         Ok(config) => self.write(|ctx| ctx.misc_config = config),
         Err(_) => self.write(|ctx| ctx.misc_config = MiscConfig::default()),
      }

      self.load_currency_db();
      self.load_nft_db();
      self.load_pool_manager();
      self.load_client_manager();
      self.load_price_manager();
      self.load_or_create_address_book();
      self.load_agent_profiles();
      self.load_agent_audit();

      Ok((master_info, info.argon2))
   }

   pub fn save_price_manager(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error saving Price Manager: {:?}", e);
            return;
         }
      };
      let manager = self.price_manager();
      match manager.save_to_file(&key) {
         Ok(_) => tracing::trace!("Price Manager saved"),
         Err(e) => tracing::error!("Error saving Price Manager: {:?}", e),
      }
   }

   /// Load sealed `price_data.data` into the live handle (no-op if the file is missing).
   pub fn load_price_manager(&self) {
      match PriceManagerHandle::exists() {
         Ok(true) => {}
         Ok(false) => {
            tracing::warn!("Price Manager file missing, skipping load");
            return;
         }
         Err(e) => {
            tracing::error!("Error checking Price Manager: {:?}", e);
            return;
         }
      }

      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading Price Manager: {:?}", e);
            return;
         }
      };

      let manager = self.price_manager();
      if let Err(e) = manager.load_from_file(&key) {
         tracing::error!("Error loading Price Manager: {:?}", e);
      }
   }

   /// Open `tx_history.db`, migrate any txs still embedded in WalletState, then
   /// clear that field and re-save wallet state so the old blob shrinks.
   pub fn load_tx_db(&self) {
      let key = match self.read_vault(|vault| vault.wallet_state_key()) {
         Ok(k) => k,
         Err(e) => {
            tracing::error!("Error loading Tx history: {:?}", e);
            return;
         }
      };

      let tx_db = match TxDBHandle::open(&key) {
         Ok(db) => db,
         Err(e) => {
            tracing::error!("Error opening Tx history db: {:?}", e);
            let legacy = self.read_wallet_state(|ws| ws.tx_db.clone());
            self.write(|ctx| ctx.tx_db = legacy);
            return;
         }
      };

      let legacy = self.read_wallet_state(|ws| ws.tx_db.clone());
      match tx_db.import_legacy(&legacy) {
         Ok(true) => {
            self.write_wallet_state(|ws| {
               ws.tx_db = TxDBHandle::new();
            });
            self.write(|ctx| ctx.tx_db = tx_db);
            if let Err(e) = self.save_wallet_state() {
               tracing::error!(
                  "Error saving WalletState after tx db migration: {:?}",
                  e
               );
            } else {
               tracing::info!("Migrated transaction history to tx_history.db");
            }
         }
         Ok(false) => {
            self.write(|ctx| ctx.tx_db = tx_db);
         }
         Err(e) => {
            tracing::error!("Error migrating Tx history to redb: {:?}", e);
            self.write(|ctx| ctx.tx_db = legacy);
         }
      }
   }

   /// Write `disabled_chains.json` from the live set, keeping the caller's error.
   pub fn try_save_disabled_chains(&self) -> Result<(), anyhow::Error> {
      self.read(|ctx| ctx.disabled_chains.clone()).save_to_file()
   }

   pub fn save_disabled_chains(&self) {
      match self.try_save_disabled_chains() {
         Ok(_) => tracing::trace!("Disabled Chains saved"),
         Err(e) => tracing::error!("Error saving disabled chains: {:?}", e),
      }
   }

   /// Write `misc_config.json` from the live config.
   ///
   /// The General page spawns the same save from the frame path; a caller that is not a frame gets the
   /// result, so a refused write is reported rather than left in the log.
   pub fn save_misc_config(&self) -> Result<(), anyhow::Error> {
      self.read(|ctx| ctx.misc_config.clone()).save()
   }

   /// Read `data/bundler_url.data` into the live context.
   ///
   /// A missing file is a first run, and the default for Ethereum is the answer then — the same value the
   /// page starts with, so an unset bundler and an unread one behave alike.
   pub fn load_bundler_url(&self) -> Result<(), anyhow::Error> {
      let key = self.read_vault(|vault| vault.wallet_state_key())?;

      let url = if BundlerUrl::exists()? {
         BundlerUrl::load(&key)?
      } else {
         BundlerUrl::default()
      };

      self.write(|ctx| ctx.bundler_url = url);
      Ok(())
   }

   /// The bundler URL the running app would use.
   pub fn bundler_url(&self) -> BundlerUrl {
      self.read(|ctx| ctx.bundler_url.clone())
   }

   /// Seal and write `data/bundler_url.data`, keeping the live copy in step.
   pub fn save_bundler_url(&self, url: BundlerUrl) -> Result<(), anyhow::Error> {
      let key = self.read_vault(|vault| vault.wallet_state_key())?;
      url.save(&key)?;
      self.write(|ctx| ctx.bundler_url = url);
      Ok(())
   }
}
