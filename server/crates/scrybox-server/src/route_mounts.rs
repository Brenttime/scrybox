//! Route-group mounting for [`crate::app`]: each `mount_*` adds one
//! group of native routes when a database is available.

use super::{
    admin_users, any, auth_routes, backup, card_art, cards_meta, cards_tags, cardscan,
    catalog_build, catalog_read, collection, collection_writes, cvscan, deck_planning,
    decks_combos, decks_reads, decks_writes, export, get, limited, lists_body_writes, lists_reads,
    lists_writes, manabox, marketplace, middleware, model_assets, moxfield, post, precons, proxy,
    rules, search, search_history, secret_lair, seed_cards, sets, settings, shared, spa,
    static_assets, stats, stats_subs, AppState, RRoute, Router,
};

/// Collection/search/stats groups: the hot read+write core.
pub(super) fn mount_core_routes(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    // Ported API routes are enabled with the database. Non-GET methods on
    // an owned path still proxy to Node (the handler dispatches internally).
    let router = if state.owns("collection") {
        // Background pre-warm (iter 14, owner hint): pre-builds post-bump
        // bodies for recently-requested shapes through the shared
        // single-flight slot, so the first request after a write never
        // rides the blocking build. Bodies come from the identical
        // build path — strict parity untouched. Ops kill switch:
        // SCRYBOX_COLLECTION_PREWARM=0 restores iter-12 behavior exactly.
        // Unset (Err) must prewarm, same as the original
        // `.map(|v| v != "0").unwrap_or(true)`.
        if std::env::var("SCRYBOX_COLLECTION_PREWARM").map_or(true, |v| v != "0") {
            collection::spawn_refresher(state);
        }
        router.rroute("/api/collection", any(collection::handle))
    } else {
        router
    };
    let router = if state.owns("search") {
        // Gate D iter-24: deferred malloc_trim for the search cache's
        // churned bodies (rev-prune/eviction arm the flag; this timer pays
        // it back, never a serving thread).
        search::spawn_trim_timer(state);
        router.rroute("/api/search", any(search::handle))
    } else {
        router
    };
    let router = mount_deck_planning_routes(router, state);
    // Collection WRITE group (cardlist / bulk / PUT+DELETE :id). The
    // handlers dispatch internally: methods the port does not own, and the
    // PUT card_id branch whose target printing is not in card_cache (Node
    // would hydrate it from Scryfall), are proxied to Node untouched.
    let router = if state.owns("collection_writes") {
        router
            .rroute(
                "/api/collection/cardlist",
                any(collection_writes::handle_cardlist),
            )
            .rroute("/api/collection/bulk", any(collection_writes::handle_bulk))
            .rroute("/api/collection/{id}", any(collection_writes::handle_entry))
    } else {
        router
    };
    // Collection ADD group (iter 24): POST /api/collection and POST
    // /api/collection/bulk-add. Registered as a `post`-only MethodRouter on
    // /api/collection so it overrides the `collection` group's `any` fallback
    // for POST only; GET keeps answering. Any add whose card (or localized
    // printing) is not in card_cache — Node would fetch it from Scryfall —
    // forwards to Node untouched, so the Rust port never needs a Scryfall
    // client (that's lane B's scryfallApi territory).
    let router = if state.owns("collection_adds") {
        // With the `collection` group mounted, its `any()` fallback answers
        // every non-POST method and the merged POST entry wins for POST.
        // Alone, this group must NOT swallow GET with a 405 — when the
        // collection group is absent, the MethodRouter falls through to the
        // Node proxy for other methods.
        let adds = if state.owns("collection") {
            post(collection_writes::handle_add)
        } else {
            post(collection_writes::handle_add).fallback(proxy)
        };
        router.rroute("/api/collection", adds).rroute(
            "/api/collection/bulk-add",
            any(collection_writes::handle_bulk_add),
        )
    } else {
        router
    };
    if state.owns("stats") {
        // Background refresher (iter 13): polls the revision counter and
        // pre-builds post-bump bodies for recently-active users. Lives with
        // the router (same runtime); tests that build a Router get it too,
        // which is the point — the bounded-staleness tests exercise it.
        stats::spawn_refresher(state);
        router.rroute("/api/stats", any(stats::handle))
    } else {
        router
    }
}

/// Deck Planning's catalog: net-new, no Node twin (the legacy Node backend
/// is gone) and no parity constraints — a plain GET-only route. Split out of
/// `mount_core_routes` to keep that function under the SB008 line limit.
fn mount_deck_planning_routes(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    if state.owns("deck_planning") {
        router.rroute(
            "/api/deckplanning/catalog",
            get(deck_planning::handle_catalog),
        )
    } else {
        router
    }
}

/// Stats sub-endpoints, auth, sets, tags, search-history, shared.
pub(super) fn mount_stats_auth_routes(
    router: Router<AppState>,
    state: &AppState,
) -> Router<AppState> {
    let router = if state.owns("stats_subs") {
        // GET /api/stats/history, /api/stats/networth, /api/stats/top-mover
        // (iter 25). commander-of-the-day stays on Node (Scryfall leg is
        // Lane B surface — forwarding it whole-request would not make it
        // native). Exact paths only: '/api/stats/' trailing-slash variants
        // keep Express's loose-match answer through the proxy, same policy
        // as the /stats mount, and mounting these never changes what
        // /api/stats itself resolves to — the groups stay independent.
        router
            .rroute("/api/stats/history", any(stats_subs::handle_history))
            .rroute("/api/stats/networth", any(stats_subs::handle_networth))
            .rroute("/api/stats/top-mover", any(stats_subs::handle_top_mover))
    } else {
        router
    };
    // Auth route group (iter 20, FULL PORT P1): everything under /api/auth
    // not in the known-route table is proxied by the handler itself, so
    // Express keeps authoring the 404 pages.
    let router = if state.owns("auth") {
        router
            .rroute("/api/auth", any(auth_routes::handle))
            .rroute("/api/auth/{*rest}", any(auth_routes::handle))
    } else {
        router
    };
    // Sets route group (Lane B unit 1): native GET /api/sets (flat + tree).
    let router = if state.owns("sets") {
        router.rroute("/api/sets", any(sets::handle))
    } else {
        router
    };
    // Cards tags group (Lane B unit 2a): Tagger oracle views. Methods/paths
    // the port does not own proxy to Node untouched, so Express still
    // authors everything else under /api/cards (e.g. /cards/highlight).
    let router = if state.owns("cards_tags") {
        router
            .rroute("/api/cards/{id}/oracle", any(cards_tags::handle_oracle))
            .rroute("/api/cards/{id}/legalities", any(cards_tags::handle_legalities))
            .rroute(
                "/api/cards/{id}/oracle-tags",
                any(cards_tags::handle_oracle_tags),
            )
            .rroute("/api/cards/role-tags", any(cards_tags::handle_role_tags))
            .rroute("/api/cards/tag-stats", any(cards_tags::handle_tag_stats))
    } else {
        router
    };
    // Search-history + shared group (iter 27): the "stats/sets/search-history/
    // shared" P2 cluster's remainder. search-history owns exactly
    // /api/search-history (trailing-slash variants keep Express's
    // loose-match answer through the proxy, per the iter-25 ruling); shared
    // owns the PUBLIC GET /api/shared/:token (Node mounts it above the auth
    // gate — Rust answers it without any session too). Methods/paths the
    // port does not own proxy to Node untouched.
    let router = if state.owns("search_history") {
        router.rroute("/api/search-history", any(search_history::handle))
    } else {
        router
    };
    if state.owns("shared") {
        router.rroute("/api/shared/{token}", any(shared::handle))
    } else {
        router
    }
}

/// Settings, precons, rules.
pub(super) fn mount_settings_routes(
    router: Router<AppState>,
    state: &AppState,
) -> Router<AppState> {
    // Lane A iter-34: settings group (GET/PUT /api/settings,
    // GET /api/settings/version) under `settings`. Other methods ride the
    // catch-all proxy — never 405.
    let router = if state.owns("settings") {
        router
            .rroute("/api/settings", any(settings::route_settings))
            .rroute("/api/settings/version", any(settings::route_version))
    } else {
        router
    };
    // Lane A iter-35: precons group (GET /api/precons, POST
    // /api/precons/import) under `precons`. Handlers self-check
    // group+method and forward anything else — never 405/404 locally.
    let router = if state.owns("precons") {
        router
            .rroute("/api/precons", any(precons::route_precons))
            .rroute("/api/precons/import", any(precons::route_import))
    } else {
        router
    };
    // Lane A iter-36: rules group (GET /api/rules, GET /api/rules/keywords)
    // under `rules`. Handlers self-check group+method and forward anything
    // else — never 405/404 locally.
    if state.owns("rules") {
        router
            .rroute("/api/rules", any(rules::route_rules))
            .rroute("/api/rules/keywords", any(rules::route_keywords))
    } else {
        router
    }
}

/// Catalog reads/builds, model assets, admin seeding.
pub(super) fn mount_catalog_routes(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    // Lane B unit 2b: catalog_art = the stateless card-art reads and the
    // two DB/FS-only catalog views. Unit 6d: the mutating card-art legs
    // (POST upload, DELETE) joined them natively via route_card; the
    // build-control routes stay unregistered so the catch-all proxies them.
    let router = if state.owns("catalog_art") {
        router
            .rroute("/api/card-art/index", any(card_art::handle_index))
            // matchit has no `{param}.png` suffix segments — Node's route is
            // `/:cardId.png`; route_card dispatches GET/POST/DELETE on the
            // decoded id and proxies anything outside the group's shapes.
            .rroute("/api/card-art/{cardId}", any(card_art::route_card))
            .rroute(
                "/api/admin/catalogs/languages",
                any(catalog_read::handle_catalog_languages),
            )
            .rroute("/api/scan-sets", any(catalog_read::handle_scan_sets))
    } else {
        router
    };
    // Lane B unit 6c: catalog_build = the admin build-control group +
    // modelAssets. Without a database, the fallback handles these paths.
    let router = if state.owns("catalog_build") {
        router
            .rroute("/api/admin/catalogs", any(catalog_build::handle_catalogs))
            .rroute(
                "/api/admin/catalogs/progress",
                any(catalog_build::handle_catalogs),
            )
            .rroute(
                "/api/admin/catalogs/build",
                any(catalog_build::handle_catalogs),
            )
            .rroute(
                "/api/admin/catalogs/stop",
                any(catalog_build::handle_catalogs),
            )
            .rroute("/api/admin/models", any(model_assets::handle_models))
            .rroute(
                "/api/admin/models/download",
                any(model_assets::handle_models),
            )
            .rroute(
                "/api/admin/models/scan-index",
                any(model_assets::handle_models),
            )
            .rroute(
                "/api/admin/models/scan-index/refresh",
                any(model_assets::handle_models),
            )
    } else {
        router
    };
    // Lane A iter-49: POST /api/admin/seed-cards (admin.js:19 — the last
    // Lane-A route) under `seed_cards`. Non-POST rides the proxy verbatim
    // (Node's router.use auth + final-handler 404 chain). (Iter-50: after
    // the 22:25 adjudication, lane B's seed_cards failed parity on
    // ps_seed_oversize_no_token — global normalJson 413 above auth — so the
    // Lane-A twin is authoritative; see PROGRESS.)
    if state.owns("seed_cards") {
        router.rroute("/api/admin/seed-cards", any(seed_cards::route_seed_cards))
    } else {
        router
    }
}

/// Decks (reads/writes/combos).
pub(super) fn mount_decks_routes(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    // Lane A iter-28/29/30: deck writes (PUT/DELETE + POST/checkout/return,
    // `decks_writes`) and deck reads (GET list / detail / locations,
    // `decks_reads`). Both groups share the /api/decks and /api/decks/{id}
    // shapes, so one dispatcher route owns each: GET goes to decks_reads
    // when that group is on, POST/PUT/DELETE to decks_writes, and everything
    // else (or groups that are off) falls through to the catch-all proxy —
    // never 405 here.
    let router = if state.owns("decks_reads") {
        router
            .rroute(
                "/api/decks/card-matches",
                any(lists_reads::handle_deck_card_matches),
            )
            .rroute(
                "/api/decks/{id}/locations",
                any(decks_reads::handle_locations),
            )
    } else {
        router
    };
    // Lane A iter-5: provider-read pair (Commander Spellbook combos proxy +
    // EDHREC synergy map) under the `decks_combos` name. Off -> the catch-all
    // proxies both untouched.
    let router = if state.owns("decks_combos") {
        router
            .rroute("/api/decks/{id}/combos", any(decks_combos::handle_combos))
            .rroute("/api/decks/{id}/synergy", any(decks_combos::handle_synergy))
    } else {
        router
    };
    let router = if state.owns("decks_reads") && state.owns("decks_writes") {
        router.rroute("/api/decks", any(decks_writes::route_collection))
    } else if state.owns("decks_reads") {
        router.rroute("/api/decks", any(decks_reads::handle_list))
    } else if state.owns("decks_writes") {
        router.rroute("/api/decks", any(decks_writes::handle_create))
    } else {
        router
    };
    let router = if state.owns("decks_reads") || state.owns("decks_writes") {
        router.rroute("/api/decks/{id}", any(decks_reads::route_entry))
    } else {
        router
    };
    if state.owns("decks_writes") {
        router
            .rroute("/api/decks/{id}/boards", any(decks_writes::handle_boards))
            .rroute(
                "/api/decks/{id}/cards/{card_id}",
                any(decks_writes::handle_card),
            )
            .rroute("/api/decks/{id}/cards", any(decks_writes::handle_add_card))
            .rroute(
                "/api/decks/{id}/register-collection",
                any(decks_writes::handle_register),
            )
            .rroute(
                "/api/decks/{id}/checkout",
                any(decks_writes::handle_checkout),
            )
            .rroute("/api/decks/{id}/return", any(decks_writes::handle_return))
    } else {
        router
    }
}

/// Limited, secret lair, import/export, card meta, admin users.
pub(super) fn mount_reads_routes(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    // Lane A iter-48: POST /api/limited/analyze (routes/limited.js) under
    // `limited`. The handler self-checks the method; anything else rides the
    // proxy so Node's final-handler 404 (router.post does not match) is kept.
    let router = if state.owns("limited") {
        router.rroute("/api/limited/analyze", any(limited::handle))
    } else {
        router
    };
    // Lane A iter-37: secret_lair group (GET /api/secret-lair,
    // GET /api/secret-lair/preview, POST /api/secret-lair/add) under
    // `secret_lair`. Handlers self-check group+method and forward anything
    // else — never 405/404 locally.
    let router = if state.owns("secret_lair") {
        router
            .rroute("/api/secret-lair", any(secret_lair::route_search))
            .rroute("/api/secret-lair/preview", any(secret_lair::route_preview))
            .rroute("/api/secret-lair/add", any(secret_lair::route_add))
    } else {
        router
    };
    // Lane A iter-38: export group (routes/importExport.js) under `export`:
    // GET /api/export, POST /api/export (view subset), POST /api/import.
    // Handlers self-check owns+method and proxy everything else.
    let router = if state.owns("export") {
        router
            .rroute(
                "/api/export",
                any(export::route_export).post(export::route_export_post),
            )
            .rroute("/api/import", any(export::route_import))
    } else {
        router
    };
    // Lane A iter-39: cards-meta group (stats.js card routes + the
    // collection.js suggest) under `cards_meta`: POST /api/cards/highlight,
    // GET /api/cards/{id}/decks, GET /api/cards/{id}/price-history,
    // GET /api/stats/commander-of-the-day, GET /api/suggest.
    // Handlers self-check owns+method and proxy everything else.
    let router = if state.owns("cards_meta") {
        router
            .rroute("/api/cards/highlight", any(cards_meta::handle_highlight))
            .rroute("/api/cards/{id}/decks", any(cards_meta::handle_card_decks))
            .rroute(
                "/api/cards/{id}/price-history",
                any(cards_meta::handle_price_history),
            )
            .rroute(
                "/api/stats/commander-of-the-day",
                any(cards_meta::handle_cotd),
            )
            .rroute("/api/suggest", any(cards_meta::handle_suggest))
    } else {
        router
    };
    // Lane A iter-40: admin USERS group (GET/POST /api/admin/users,
    // PUT/DELETE /api/admin/users/:id) under `admin_users`. The rest of
    // admin.js (seed-cards, catalogs, models, backups) is Lane B's unit-4
    // surface; everything unmatched here rides the catch-all proxy —
    // never a local 404/405.
    if state.owns("admin_users") {
        router
            .rroute("/api/admin/users", any(admin_users::route_users))
            .rroute("/api/admin/users/{id}", any(admin_users::route_user))
    } else {
        router
    }
}

/// Marketplace (accounts/recent/preview/add). Registered before the lists
/// group to preserve the historical `ROUTE_PATS` registration sequence
/// (marketplace → lists → moxfield → manabox): `express_canonical_path`'s
/// `max_by` resolves equal route keys to the last-registered pattern.
pub(super) fn mount_marketplace_routes(
    router: Router<AppState>,
    state: &AppState,
) -> Router<AppState> {
    // Lane A iter-41: MARKETPLACE slice 1 (GET/PUT /api/marketplace/accounts,
    // GET /api/marketplace/recent/:source) under `marketplace`. POST
    // /preview and POST /add (orderFromRequest + parseOrderPayload + the
    // bulkAddToCollection core) are slice 2 and stay proxied; unmatched
    // methods ride the catch-all proxy, never a local 404/405.
    if state.owns("marketplace") {
        router
            .rroute(
                "/api/marketplace/accounts",
                any(marketplace::route_accounts),
            )
            .rroute(
                "/api/marketplace/recent/{source}",
                any(marketplace::route_recent),
            )
            .rroute("/api/marketplace/preview", any(marketplace::route_preview))
            .rroute("/api/marketplace/add", any(marketplace::route_add))
    } else {
        router
    }
}

/// Moxfield sync, `ManaBox` sync + backup job.
pub(super) fn mount_moxfield_manabox_routes(
    router: Router<AppState>,
    state: &AppState,
) -> Router<AppState> {
    // Lane B unit 3a: Moxfield sync — status, author CRUD, forced syncs,
    // per-deck enable switch. The 20-second scheduler + boot catch-up ride
    // the same database-availability gate (Node's twin is disabled
    // with SCRYBOX_DISABLE_MOXFIELD_SCHEDULER, server.js).
    let router = if state.owns("moxfield") {
        // Scheduler lifecycle mirrors Node's server.js switch. Lane-B
        // iter-49 cutover: the live tick is Rust-owned — restart-rust-b.sh defaults
        // SCRYBOX_DISABLE_MOXFIELD_SCHEDULER=0 and the Node container boots
        // with the /app/moxfield.disabled flag file (docker-cp overlay on
        // server.js) so exactly one side ticks. Set the env to 1 (e.g.
        // SCRYBOX_DISABLE_MOXFIELD_SCHEDULER_B=1) to quiesce this instance;
        // tick/boot-catch-up semantics are also proven by cargo tests.
        let sched_off = std::env::var("SCRYBOX_DISABLE_MOXFIELD_SCHEDULER")
            .is_ok_and(|v| v == "true" || v == "1");
        if sched_off {
            tracing::info!("Moxfield scheduler disabled (SCRYBOX_DISABLE_MOXFIELD_SCHEDULER) — no tick runs on this instance");
        } else {
            moxfield::spawn_scheduler(state);
        }
        router
            .rroute("/api/moxfield", any(moxfield::handle_status))
            .rroute("/api/moxfield/authors", any(moxfield::handle_add_author))
            .rroute(
                "/api/moxfield/authors/{id}",
                any(moxfield::handle_delete_author),
            )
            .rroute(
                "/api/moxfield/authors/{id}/sync-decklist",
                any(moxfield::handle_sync_decklist),
            )
            .rroute(
                "/api/moxfield/authors/{id}/sync-contents",
                any(moxfield::handle_sync_contents),
            )
            .rroute(
                "/api/moxfield/decks/{publicId}/sync",
                any(moxfield::handle_deck_sync),
            )
            .rroute(
                "/api/moxfield/decks/{publicId}",
                any(moxfield::handle_deck_update),
            )
    } else {
        router
    };
    // Lane B unit 3b: ManaBox sync + backup job, both enabled with the
    // database. iter-49 cutover: the live 24h timer is
    // Rust-owned — restart-rust-b.sh defaults SCRYBOX_DISABLE_AUTO_BACKUP=0
    // and the Node container boots with /app/auto-backup.disabled
    // (docker-cp overlay on server.js). Set the env to 1 to quiesce this
    // instance for a quiesced-DB run.
    let router = if state.owns("manabox_backup") {
        let backup_off =
            std::env::var("SCRYBOX_DISABLE_AUTO_BACKUP").is_ok_and(|v| v == "true" || v == "1");
        if backup_off {
            tracing::info!("Auto-backup disabled (SCRYBOX_DISABLE_AUTO_BACKUP) — no timer runs on this instance");
        } else {
            backup::spawn_auto_backup(state);
        }
        router
            .rroute("/api/manabox-sync/preview", any(manabox::handle_preview))
            .rroute("/api/manabox-sync/apply", any(manabox::handle_apply))
            .rroute("/api/manabox-sync/runs", any(manabox::handle_runs))
            .rroute(
                "/api/manabox-sync/runs/{id}/report",
                any(manabox::handle_report),
            )
            .rroute("/api/admin/backups", any(backup::handle_backups_collection))
            .rroute(
                "/api/admin/backups/{file}/download",
                any(backup::handle_backup_download),
            )
    } else {
        router
    };
    router
}

/// Card-list reads + body writes.
pub(super) fn mount_lists_routes(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    // Lane A iter-31: card-list READS (GET /, /card-matches, /:id,
    // /:id/cardlist) under `lists_reads`. The write routes (POST/PUT/DELETE,
    // /order, cheapest-printings, printing, bulk*) stay proxied: the
    // /api/lists/{id} dispatcher answers GET natively and forwards every
    // other method, so shapes are never 405'd here.
    let router = if state.owns("lists_reads") {
        let router = router
            .rroute(
                "/api/lists/card-matches",
                any(lists_reads::handle_card_matches),
            )
            .rroute("/api/lists/{id}", any(lists_reads::route_entry))
            .rroute(
                "/api/lists/{id}/cardlist",
                any(lists_reads::handle_cardlist),
            );
        if state.owns("lists_writes") {
            // iter-32: /api/lists POST + /order are native under lists_writes;
            // the collection dispatcher keeps GET with lists_reads.
            router
                .rroute("/api/lists", any(lists_writes::route_collection))
                .rroute("/api/lists/order", any(lists_writes::handle_order))
        } else {
            router.rroute("/api/lists", any(lists_reads::handle_collection))
        }
    } else if state.owns("lists_writes") {
        router
            .rroute("/api/lists", any(lists_writes::route_collection))
            .rroute("/api/lists/order", any(lists_writes::handle_order))
            // The /:id dispatcher answers PUT/DELETE natively here; its GET
            // leg self-checks lists_reads and proxies when that group is off.
            .rroute("/api/lists/{id}", any(lists_reads::route_entry))
    } else {
        router
    };
    // Lane A iter-33: card-list CARD-BODY writes (add card, bulk add/remove,
    // remove-from-collection, cheapest-printings, change printing, remove
    // card) use the `lists_writes` route group. Handlers self-check the group
    // and method, forwarding anything else to Node (never 405).
    if state.owns("lists_writes") {
        router
            .rroute(
                "/api/lists/{id}/cards",
                any(lists_body_writes::handle_add_card),
            )
            .rroute(
                "/api/lists/{id}/cards/bulk",
                any(lists_body_writes::handle_bulk_add),
            )
            .rroute(
                "/api/lists/{id}/cards/bulk-remove",
                any(lists_body_writes::handle_bulk_remove),
            )
            .rroute(
                "/api/lists/{id}/remove-from-collection",
                any(lists_body_writes::handle_remove_from_collection),
            )
            .rroute(
                "/api/lists/{id}/cheapest-printings",
                any(lists_body_writes::handle_cheapest_printings),
            )
            .rroute(
                "/api/lists/{id}/cards/{card_id}/printing",
                any(lists_body_writes::handle_printing),
            )
            .rroute(
                "/api/lists/{id}/cards/{card_id}",
                any(lists_body_writes::handle_remove_card),
            )
    } else {
        router
    }
}

/// Static assets, the local portal, and the SPA wildcard.
pub(super) fn mount_static_routes(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    // Lane B unit 5b: the static trio (see static_assets.rs), enabled when a
    // database is available. The portal leg additionally mirrors Node's registration
    // gate: the routes only exist when LOCAL_WEB_PORTAL_ENABLED === 'true'.
    let router = if state.owns("static_assets") {
        router
            .rroute("/scan-assets", any(static_assets::handle_scan_assets))
            // Explicit trailing-slash exacts: matchit's catch-all does NOT
            // match an empty tail, and under static_spa the SPA wildcard
            // would otherwise swallow these (live :3312-vs-:3320 diff).
            .rroute("/scan-assets/", any(static_assets::handle_scan_assets))
            .rroute(
                "/scan-assets/{*rest}",
                any(static_assets::handle_scan_assets),
            )
            .rroute("/models/cornelius.onnx", any(static_assets::handle_model))
    } else {
        router
    };
    let router = if state.owns("static_assets")
        && std::env::var("LOCAL_WEB_PORTAL_ENABLED").as_deref() == Ok("true")
    {
        router
            .rroute("/scryfall-portal", any(static_assets::handle_portal))
            .rroute("/scryfall-portal/", any(static_assets::handle_portal))
            .rroute(
                "/scryfall-portal/{*rest}",
                any(static_assets::handle_portal),
            )
    } else {
        router
    };
    // Lane B unit 5c: the SPA mount itself (see spa.rs). Registered as a
    // WILDCARD ROUTE, not the fallback: Node's catch-all sits behind every
    // API router, so unmatched /api/* must still reach the router-level
    // proxy below — the gate is Node's exact `req.path.startsWith('/api')`,
    // so even '/apifoo' proxies (on Node it next()s to finalhandler). Kill-
    // switch group `static_spa`; without a build dir the group is inert
    // (Node serves the SPA, exactly like a dist-less Node install).
    if state.owns("static_spa") && state.cfg.static_dir.is_some() {
        router
            .rroute("/", any(spa::handle))
            .rroute("/{*rest}", any(spa::handle))
    } else {
        router
    }
}

/// Cardscan and scan-match sub-routers (compression-wrapped twins).
pub(super) fn mount_scan_routes(router: Router<AppState>, state: &AppState) -> Router<AppState> {
    // Lane B unit 6a: cardscan sidecar-proxy group (see cardscan.rs). All
    // eleven router.js routes; unowned methods/paths fall through to the
    // router-level proxy, so an unavailable group is invisible. Merged as a
    // sub-router so the compression() twin wraps ONLY this group's replies
    // (axum .layer covers every route registered on that Router at the
    // time — a direct .layer here would also buffer other lanes' bodies).
    let router = if state.owns("cardscan") {
        let cs = Router::new()
            .rroute("/api/cardscan/status", any(cardscan::handle_status))
            .rroute("/api/cardscan/detect", any(cardscan::handle_detect))
            .rroute("/api/cardscan/frame", any(cardscan::handle_frame))
            .rroute("/api/cardscan/choices", any(cardscan::handle_choices))
            .rroute("/api/cardscan/cards", any(cardscan::handle_cards))
            .rroute("/api/cardscan/telemetry", any(cardscan::handle_telemetry))
            .rroute("/api/cardscan", any(cardscan::handle_scan))
            .rroute("/api/cardscan/scan", any(cardscan::handle_scan))
            .layer(middleware::from_fn(cardscan::compress));
        router.merge(cs)
    } else {
        router
    };
    // Lane B unit 6b: cvScan.js twin + POST /api/scan-match, enabled with the
    // database. Same compression() twin treatment as the
    // cardscan group (Node's global compression() gzips this JSON too).
    if state.owns("scan_match") {
        let sm = Router::new()
            .rroute("/api/scan-match", any(cvscan::handle_scan_match))
            .layer(middleware::from_fn(cardscan::compress));
        router.merge(sm)
    } else {
        router
    }
}
