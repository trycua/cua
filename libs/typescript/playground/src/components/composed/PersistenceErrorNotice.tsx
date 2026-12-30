import { CircleAlert, X } from 'lucide-react';
import { usePlayground } from '../../hooks/usePlayground';

/** Tells the user that their latest changes were not saved. */
export function PersistenceErrorNotice() {
  const { state, dispatch } = usePlayground();
  if (!state.persistenceError) return null;

  return (
    <div
      role="alert"
      className="m-3 flex items-start gap-2 rounded-md border border-neutral-200 bg-white p-3 text-sm dark:border-neutral-700 dark:bg-neutral-900"
    >
      <CircleAlert className="mt-0.5 h-4 w-4 flex-shrink-0 text-red-600 dark:text-red-400" />
      <div className="flex-1">
        <p className="font-medium text-neutral-900 dark:text-white">Changes not saved</p>
        <p className="text-neutral-700 dark:text-neutral-300">{state.persistenceError}</p>
      </div>
      <button
        type="button"
        aria-label="Dismiss"
        onClick={() => dispatch({ type: 'SET_PERSISTENCE_ERROR', payload: null })}
        className="rounded-md p-1 text-neutral-500 hover:bg-neutral-100 dark:hover:bg-neutral-800"
      >
        <X className="h-4 w-4" />
      </button>
    </div>
  );
}
