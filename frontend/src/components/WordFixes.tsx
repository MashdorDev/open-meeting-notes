import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { toast } from 'sonner';
import { ArrowRight, SpellCheck, X } from 'lucide-react';
import { Button } from './ui/button';
import { Input } from './ui/input';
import { Label } from './ui/label';

interface WordFix {
  heard: string;
  meant: string;
}

/**
 * Names the model keeps getting wrong, as "heard -> meant" pairs. They are
 * applied when a meeting is saved and when its text is improved, so they
 * show in saved meetings, not in the live transcript.
 */
export function WordFixes() {
  const [fixes, setFixes] = useState<WordFix[]>([]);
  const [loadError, setLoadError] = useState<string | null>(null);
  // Typed but not saved yet: closing Settings with the cursor in a field
  // may unmount it without a blur.
  const unsaved = useRef<WordFix[] | null>(null);

  const save = async (next: WordFix[]) => {
    unsaved.current = null;
    try {
      await invoke('set_word_fixes', { fixes: next });
    } catch (error) {
      toast.error('Could not save word fixes', { description: String(error) });
    }
  };

  useEffect(() => {
    invoke<WordFix[]>('get_word_fixes')
      .then((saved) => setFixes(saved.length ? saved : [{ heard: '', meant: '' }]))
      .catch((error) => setLoadError(String(error)));
    return () => {
      if (unsaved.current) void save(unsaved.current);
    };
  }, []);

  const update = (index: number, field: keyof WordFix, value: string) =>
    setFixes((current) => {
      const next = current.map((fix, i) => (i === index ? { ...fix, [field]: value } : fix));
      unsaved.current = next;
      return next;
    });

  const remove = (index: number) => {
    const next = fixes.filter((_, i) => i !== index);
    setFixes(next.length ? next : [{ heard: '', meant: '' }]);
    save(next);
  };

  return (
    <div>
      <Label className="flex items-center gap-2 text-sm font-medium text-gray-700 mb-1">
        <SpellCheck className="h-4 w-4 text-gray-500" />
        Word fixes
      </Label>
      <p className="mx-1 mb-2 text-xs text-gray-500">
        Names the transcript gets wrong. Saved meetings show the right word.
      </p>
      {loadError ? (
        <p className="mx-1 text-xs text-red-600">{loadError}. Fix or remove word-fixes.json to edit the list.</p>
      ) : (
      <div className="mx-1 space-y-2">
        {fixes.map((fix, index) => (
          <div key={index} className="flex items-center gap-2">
            <Input
              value={fix.heard}
              placeholder="Heard, e.g. lost drive"
              aria-label="Heard"
              onChange={(e) => update(index, 'heard', e.target.value)}
              onBlur={() => save(fixes)}
            />
            <ArrowRight className="h-4 w-4 shrink-0 text-gray-400" />
            <Input
              value={fix.meant}
              placeholder="Meant, e.g. Lost Tribe"
              aria-label="Meant"
              onChange={(e) => update(index, 'meant', e.target.value)}
              onBlur={() => save(fixes)}
            />
            <Button variant="ghost" size="icon" aria-label="Remove" onClick={() => remove(index)}>
              <X className="h-4 w-4" />
            </Button>
          </div>
        ))}
        <Button variant="outline" size="sm" onClick={() => setFixes([...fixes, { heard: '', meant: '' }])}>
          Add a word
        </Button>
      </div>
      )}
    </div>
  );
}
