/**
 * Keeps provider, tool and request text out of the log records eve writes to the console.
 *
 * `tracePolicy` governs spans and the error objects eve logs in a session. This applies one rule to
 * the whole record, in or out of a session: ids, codes and names are printed, free text is not.
 *
 * **Everything is withheld unless it is listed here.** A record keeps its namespace, its line if that is
 * one of {@link EVE_SAFE_LINES}, and the listed fields whose value is a number, a boolean or a single
 * token; an error type must also be a known one. `withheld` counts the fields left out. So a line or field eve adds later is dropped, not printed.
 *
 * It sits on the console because eve offers no hook, and because eve chooses retry and recovery from the
 * provider's error text: changing the error itself would change what the agent does.
 */
/**
 * The lines printed as they are: fixed text in eve, for what an operator of these agents acts on. Each
 * agent's tests check that eve still contains every one.
 */
export declare const EVE_SAFE_LINES: ReadonlySet<string>;
/**
 * Install the guard on this process's console. Call it from the agent's instrumentation, which eve loads
 * before it serves anything. Calling it again does nothing, from this copy of the module or another.
 *
 * Does nothing under `eve dev` (`EVE_DEV=1`): those records stay on the developer's machine, where the
 * provider's text is what they are looking for.
 */
export declare function guardEveLogs(): void;
