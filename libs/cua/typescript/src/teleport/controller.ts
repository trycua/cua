/**
 * {@link TeleportPickerController}: the headless state machine bound to a
 * {@link TeleportHost}. Frameworks subscribe to it (React:
 * `useSyncExternalStore(c.subscribe, () => c.state)`; the web component
 * re-renders on each change).
 */

import {
  type CatalogEntry,
  type PickerEvent,
  type PickerState,
  type TeleportHost,
  canConfirm,
  canPlan,
  initialState,
  planSensitive,
  reduce,
} from "./model.js"

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e)
}

export interface ControllerOptions {
  spaceName: string
  /** Jump straight to the options for this app (a drop or window drag). */
  preselect?: { entry: CatalogEntry; files?: string[] }
}

export class TeleportPickerController {
  #state: PickerState
  #listeners = new Set<() => void>()
  #generation = 0
  /** The plan or run whose answers count; another app or a newer one ends it. */
  #flow = 0
  readonly host: TeleportHost

  constructor(host: TeleportHost, options: ControllerOptions) {
    this.host = host
    this.#state = initialState(options.spaceName)
    if (options.preselect) {
      this.#state = reduce(this.#state, {
        type: "preselect",
        entry: options.preselect.entry,
        files: options.preselect.files ?? [],
      })
    }
  }

  get state(): PickerState {
    return this.#state
  }

  /** Subscribe to changes; returns the unsubscribe. */
  subscribe = (listener: () => void): (() => void) => {
    this.#listeners.add(listener)
    return () => this.#listeners.delete(listener)
  }

  dispatch = (event: PickerEvent): void => {
    if (event.type === "preselect") this.#flow++
    const next = reduce(this.#state, event)
    if (next === this.#state) return
    this.#state = next
    for (const l of [...this.#listeners]) l()
    // Back from a failed catalog load is a retry; nothing else leaves "loading".
    if (event.type === "back" && next.step === "loading") void this.load()
  }

  /** Loads (or reloads) the catalog. */
  async load(): Promise<void> {
    const gen = ++this.#generation
    try {
      const entries = await this.host.catalog()
      if (gen === this.#generation) this.dispatch({ type: "loaded", entries })
    } catch (e) {
      // A preselected flow does not need the catalog: failing it here would
      // hide a teleport that is still running.
      if (gen === this.#generation && this.#awaitsCatalog()) {
        this.dispatch({ type: "failed", message: message(e), cause: e })
      }
    }
  }

  #awaitsCatalog(): boolean {
    const { step, errorBack } = this.#state
    const shown = step === "error" ? errorBack : step
    return shown === "loading" || shown === "pick"
  }

  /** Opens the options for the selected (or given) app. */
  choose(id?: string): void {
    this.dispatch(id === undefined ? { type: "choose" } : { type: "choose", id })
  }

  /** Opens the native chooser and adds what the user picked. */
  async chooseFiles(): Promise<void> {
    if (!this.host.chooseFiles) return
    const { entry } = this.#state
    // The chooser stays open while the person goes on: its answer is for this app only.
    const current = () => this.#state.step === "options" && this.#state.entry === entry
    try {
      const files = await this.host.chooseFiles()
      if (files.length && current()) this.dispatch({ type: "files", files })
    } catch (e) {
      if (current()) this.dispatch({ type: "failed", message: message(e), cause: e })
    }
  }

  /** Starts a plan or run; the result says whether its answers are still for what is shown. */
  #startFlow(step: "planning" | "running"): () => boolean {
    const flow = ++this.#flow
    return () => this.#flow === flow && this.#state.step === step
  }

  /** Builds the plan (sizes, installs, consent items). */
  async plan(): Promise<void> {
    const s = this.#state
    if (s.step !== "options" || !canPlan(s) || !s.entry || !s.move) return
    const current = this.#startFlow("planning")
    this.dispatch({ type: "plan" })
    try {
      const groups = planSensitive(s)
      const plan = await this.host.plan(s.entry, {
        moves: s.move,
        // The core takes files only with this move; the others leave them behind.
        files: s.move === "app_with_files" ? s.files : [],
        ...(groups.length ? { sensitiveGroups: groups } : {}),
      })
      if (current()) this.dispatch({ type: "planned", plan })
    } catch (e) {
      if (current()) this.dispatch({ type: "failed", message: message(e), cause: e })
    }
  }

  /** Runs the approved plan with the user's consent. */
  async confirm(): Promise<void> {
    const s = this.#state
    if (s.step !== "consent" || !canConfirm(s) || !s.plan) return
    const plan = s.plan
    const current = this.#startFlow("running")
    this.dispatch({ type: "confirm" })
    try {
      const report = await this.host.run(
        plan,
        {
          approved: true,
          acknowledgeSensitive: s.acknowledged,
          saveToKeyvault: s.saveToKeyvault,
          acknowledgeRelayPlaintext: s.acknowledgedRelayPlaintext,
        },
        (event) => {
          if (current()) this.dispatch({ type: "progress", event })
        },
      )
      if (current()) this.dispatch({ type: "finished", report })
    } catch (e) {
      if (current()) this.dispatch({ type: "failed", message: message(e), cause: e })
    }
  }
}
