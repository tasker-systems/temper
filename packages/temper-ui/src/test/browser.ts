import type { Cookies } from '@sveltejs/kit';

/**
 * A browser's cookie store, for tests of what a session looks like once responses have landed.
 *
 * A request sees the cookies the browser held when it was SENT, and changes the store only when its
 * response lands. Tests choose that order, which is the whole point: concurrent requests are the
 * case under test.
 */
export class Browser {
	/** Oldest first, as a browser sends them. */
	readonly jar = new Map<string, string>();

	/** Send a request: its cookies, and what to call when its response reaches the browser. */
	send(): { cookies: Cookies; land: () => void; changes: Map<string, string | null> } {
		const held = new Map(this.jar);
		const changes = new Map<string, string | null>();
		const current = () => {
			const now = new Map(held);
			for (const [name, value] of changes) {
				if (value === null) now.delete(name);
				else now.set(name, value);
			}
			return now;
		};
		const cookies = {
			get: (name: string) => current().get(name),
			getAll: () => [...current()].map(([name, value]) => ({ name, value })),
			set: (name: string, value: string) => void changes.set(name, value),
			delete: (name: string) => void changes.set(name, null),
			serialize: () => '',
		} as unknown as Cookies;
		const land = () => {
			for (const [name, value] of changes) {
				if (value === null) this.jar.delete(name);
				else this.jar.set(name, value);
			}
		};
		return { cookies, land, changes };
	}
}
