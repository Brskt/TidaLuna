import { BoundedCache } from "./BoundedCache";

/**
 * Answers kept by key, the least recently used one dropped past `maxAnswers`; a failed one is
 * forgotten and the next caller asks again. `memoize` from @inrixia/helpers forgets it by rethrowing
 * from a promise nobody holds, which adds an unhandled rejection to every failure its caller already sees.
 */
export class AnswerCache<T> {
	private readonly answers: BoundedCache<string, Promise<T>>;

	constructor(maxAnswers: number = Infinity) {
		this.answers = new BoundedCache(maxAnswers);
	}

	public get size(): number {
		return this.answers.size;
	}

	public get(key: string, work: () => Promise<T>): Promise<T> {
		const kept = this.answers.get(key);
		if (kept !== undefined) return kept;

		const answer = work();
		this.answers.set(key, answer);
		// Settles without a rejection of its own: the caller holds `answer` and sees the failure.
		answer.catch(() => {
			if (this.answers.peek(key) === answer) this.answers.delete(key);
		});
		return answer;
	}

	/** Forgets one key's answer, or every answer. */
	public clear(key?: string): void {
		if (key === undefined) this.answers.clear();
		else this.answers.delete(key);
	}

	/** Forgets the answers of the keys `matches` takes. One still on its way is forgotten too: it answers its callers but is not shared. */
	public forget(matches: (key: string) => boolean): void {
		for (const key of this.answers.keys()) if (matches(key)) this.answers.delete(key);
	}
}
