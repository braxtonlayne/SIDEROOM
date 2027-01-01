// The Convert step: dropped audio tracks, partial runs and adding files while it is open (D-1079, D-1080).
export default {
  'p1162m.convert.noAudio': "None of this file's audio tracks can be converted here.",
  'p1162m.convert.audioDropped': 'Audio not included: {language} ({codec}).',
  'p1162m.convert.unknownLanguage': 'unknown language',
  'p1162m.convert.partial':
    '{done} ready, {failed} could not be converted and will not be uploaded.',
  'p1162m.convert.continue': 'Continue with {count, plural, one {# file} other {# files}}',
  'p1162m.convert.retry': 'Try failed files again',
  'p1162m.upload.busy': 'Finish or cancel the conversion before adding more files.',
} satisfies Record<string, string>;
