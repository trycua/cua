// Add Sandbox wizard modal
// Supports two paths: Local Docker, Custom URL
//
// Sub-components live in sibling files:
//   SourcePicker.tsx  - Step 1: choose source
//   PresetGrid.tsx    - Step 2a: choose Docker preset
//   LocalDockerForm.tsx - Step 2b: configure local Docker
//   CustomUrlForm.tsx - Step 2c: configure custom URL

import { useState, useCallback, useEffect, useRef } from 'react';
import { ArrowLeft } from 'lucide-react';
import { usePlayground } from '../../hooks/usePlayground';
import type { ComputerInfo } from '../../adapters/types';
import { copyText } from '../../utils/clipboard';
import { cn } from '../../utils/cn';
import { buildAgentUrl, parseHttpUrl, requireSecureAgentUrl } from '../../utils/endpointUrl';
import { getErrorMessage } from '../../utils/errors';
import { Modal } from '../ui/Modal';
import type { SandboxPreset } from '../../constants/sandboxPresets';

import { SourcePicker, type SandboxSource } from './SourcePicker';
import { PresetGrid } from './PresetGrid';
import { LocalDockerForm } from './LocalDockerForm';
import { CustomUrlForm } from './CustomUrlForm';

type WizardStep = 'source' | 'configure';

export interface AddSandboxModalProps {
  isOpen: boolean;
  onClose: () => void;
  onAdd?: (computer: ComputerInfo) => void;
  className?: string;
}

// Backward-compatible alias
export type CustomComputerModalProps = AddSandboxModalProps;

export function AddSandboxModal({ isOpen, onClose, onAdd, className }: AddSandboxModalProps) {
  const { adapters, dispatch } = usePlayground();

  const [step, setStep] = useState<WizardStep>('source');
  const [source, setSource] = useState<SandboxSource | null>(null);
  const [selectedPreset, setSelectedPreset] = useState<SandboxPreset | null>(null);

  // Local Docker form state
  const [localName, setLocalName] = useState('');
  const [localHost, setLocalHost] = useState('localhost');

  // Custom URL form state
  const [customName, setCustomName] = useState('');
  const [customAgentUrl, setCustomAgentUrl] = useState('');
  const [customVncUrl, setCustomVncUrl] = useState('');

  // Shared state
  const [isLoading, setIsLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [testStatus, setTestStatus] = useState<'idle' | 'testing' | 'success' | 'error'>('idle');
  const [copiedCommand, setCopiedCommand] = useState(false);

  // A test result only applies to the address that was tested
  const testRef = useRef<AbortController | null>(null);
  const resetTest = useCallback(() => {
    testRef.current?.abort();
    testRef.current = null;
    setTestStatus('idle');
  }, []);
  useEffect(() => () => testRef.current?.abort(), []);

  const handleLocalHostChange = useCallback(
    (host: string) => {
      setLocalHost(host);
      resetTest();
    },
    [resetTest]
  );
  const handleCustomAgentUrlChange = useCallback(
    (url: string) => {
      setCustomAgentUrl(url);
      resetTest();
    },
    [resetTest]
  );

  // Counts the times the modal was reset, so that a slow add cannot close or change it afterwards
  const resetCountRef = useRef(0);
  const resetState = useCallback(() => {
    resetCountRef.current += 1;
    setStep('source');
    setSource(null);
    setSelectedPreset(null);
    setLocalName('');
    setLocalHost('localhost');
    setCustomName('');
    setCustomAgentUrl('');
    setCustomVncUrl('');
    setError(null);
    resetTest();
    setIsLoading(false);
    setCopiedCommand(false);
  }, [resetTest]);

  const handleClose = useCallback(() => {
    resetState();
    onClose();
  }, [onClose, resetState]);

  const handleSelectSource = useCallback(
    (s: SandboxSource) => {
      setSource(s);
      setStep('configure');
      setError(null);
      resetTest();
    },
    [resetTest]
  );

  const handleBack = useCallback(() => {
    if (step === 'configure' && source === 'local' && selectedPreset) {
      setSelectedPreset(null);
      setError(null);
      resetTest();
      return;
    }
    setStep('source');
    setSource(null);
    setSelectedPreset(null);
    setError(null);
    resetTest();
  }, [step, source, selectedPreset, resetTest]);

  const handleSelectPreset = useCallback(
    (preset: SandboxPreset) => {
      setSelectedPreset(preset);
      setLocalName(preset.name);
      setError(null);
      resetTest();
    },
    [resetTest]
  );

  const handleCopyCommand = useCallback(async (command: string) => {
    if (!(await copyText(command))) return;
    setCopiedCommand(true);
    setTimeout(() => setCopiedCommand(false), 2000);
  }, []);

  const handleTestConnection = useCallback(async (agentUrl: string) => {
    setError(null);
    let baseUrl: string;
    try {
      baseUrl = requireSecureAgentUrl(agentUrl);
    } catch (err) {
      setTestStatus('error');
      setError(err instanceof Error ? err.message : 'Invalid agent URL');
      return;
    }

    testRef.current?.abort();
    const test = new AbortController();
    testRef.current = test;
    setTestStatus('testing');
    try {
      const response = await fetch(`${baseUrl}/health`, {
        signal: AbortSignal.any([test.signal, AbortSignal.timeout(5000)]),
        redirect: 'error',
      });
      if (test.signal.aborted) return;
      if (response.ok) {
        setTestStatus('success');
      } else {
        setTestStatus('error');
        setError(`Health check returned ${response.status}`);
      }
    } catch {
      if (test.signal.aborted) return;
      setTestStatus('error');
      setError('Could not connect. Make sure the container is running.');
    }
  }, []);

  const handleAddComputer = useCallback(
    async (name: string, agentUrl: string, vncUrl: string) => {
      setError(null);

      if (!name.trim()) {
        setError('Please enter a name');
        return;
      }

      try {
        requireSecureAgentUrl(agentUrl);
      } catch (err) {
        setError(err instanceof Error ? err.message : 'Invalid agent URL');
        return;
      }
      if (vncUrl && !parseHttpUrl(vncUrl)) {
        setError('Invalid VNC URL. Use an http:// or https:// URL.');
        return;
      }

      setIsLoading(true);
      const resetCount = resetCountRef.current;
      const isCurrent = () => resetCountRef.current === resetCount;

      try {
        if (adapters.computer.addCustomComputer) {
          const newComputer = await adapters.computer.addCustomComputer({
            name: name.trim(),
            vncUrl,
            agentUrl,
            status: 'running',
            isCustom: true,
          });

          // The computer is saved, so a failure from here on must not invite adding it again
          try {
            const computers = await adapters.computer.listComputers();
            dispatch({ type: 'SET_COMPUTERS', payload: computers });
          } catch (err) {
            console.error('Failed to refresh computers:', err);
            dispatch({ type: 'SET_PERSISTENCE_ERROR', payload: getErrorMessage(err) });
          }

          onAdd?.(newComputer);
          if (isCurrent()) handleClose();
        } else {
          setError('Adding custom computers is not supported');
        }
      } catch (err) {
        if (isCurrent()) setError(err instanceof Error ? err.message : 'Failed to add computer');
      } finally {
        if (isCurrent()) setIsLoading(false);
      }
    },
    [adapters, dispatch, onAdd, handleClose]
  );

  const showBackButton = step === 'configure';

  const title = (() => {
    if (step === 'source') return 'Add Sandbox';
    if (source === 'local' && !selectedPreset) return 'Choose Sandbox Type';
    if (source === 'local' && selectedPreset) return selectedPreset.name;
    if (source === 'custom') return 'Custom URL';
    return 'Add Sandbox';
  })();

  return (
    <Modal
      isOpen={isOpen}
      onClose={handleClose}
      showCloseButton={!showBackButton}
      contentClassName={cn('max-w-lg p-0', className)}
    >
      {/* Header */}
      <div className="flex items-center gap-3 border-b border-neutral-200 px-6 py-4 dark:border-neutral-700">
        {showBackButton && (
          <button
            type="button"
            onClick={handleBack}
            className="rounded-md p-1 hover:bg-neutral-100 dark:hover:bg-neutral-700"
          >
            <ArrowLeft className="h-4 w-4 text-neutral-600 dark:text-neutral-400" />
          </button>
        )}
        <h2 className="flex-1 text-lg font-semibold text-neutral-900 dark:text-white">{title}</h2>
      </div>

      {/* Content */}
      <div className="overflow-y-auto px-6 py-4" style={{ maxHeight: '70vh' }}>
        {step === 'source' && <SourcePicker onSelect={handleSelectSource} />}

        {step === 'configure' && source === 'local' && !selectedPreset && (
          <PresetGrid onSelect={handleSelectPreset} />
        )}

        {step === 'configure' && source === 'local' && selectedPreset && (
          <LocalDockerForm
            preset={selectedPreset}
            name={localName}
            onNameChange={setLocalName}
            host={localHost}
            onHostChange={handleLocalHostChange}
            onCopyCommand={handleCopyCommand}
            copiedCommand={copiedCommand}
            testStatus={testStatus}
            onTestConnection={() => handleTestConnection(buildAgentUrl(selectedPreset, localHost))}
            onAdd={() => handleAddComputer(localName, buildAgentUrl(selectedPreset, localHost), '')}
            isLoading={isLoading}
            error={error}
          />
        )}

        {step === 'configure' && source === 'custom' && (
          <CustomUrlForm
            name={customName}
            onNameChange={setCustomName}
            agentUrl={customAgentUrl}
            onAgentUrlChange={handleCustomAgentUrlChange}
            vncUrl={customVncUrl}
            onVncUrlChange={setCustomVncUrl}
            testStatus={testStatus}
            onTestConnection={() => handleTestConnection(customAgentUrl)}
            onAdd={() => handleAddComputer(customName, customAgentUrl, customVncUrl)}
            isLoading={isLoading}
            error={error}
          />
        )}
      </div>
    </Modal>
  );
}

// Backward-compatible export
export const CustomComputerModal = AddSandboxModal;
