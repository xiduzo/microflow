import {
  AudioWaveformIcon,
  BadgeQuestionMarkIcon,
  BellIcon,
  BicepsFlexedIcon,
  Bird,
  BotMessageSquareIcon,
  BracesIcon,
  Bug,
  CalculatorIcon,
  Cat,
  CircleArrowOutUpLeftIcon,
  CogIcon,
  CpuIcon,
  Dog,
  EraserIcon,
  EyeIcon,
  Figma,
  Fish,
  GaugeIcon,
  GitPullRequestClosedIcon,
  GridIcon,
  HashIcon,
  KeyboardIcon,
  KeyboardMusicIcon,
  LightbulbIcon,
  MagnetIcon,
  MonitorIcon,
  MoveUpIcon,
  Music4Icon,
  MusicIcon,
  NfcIcon,
  NotebookIcon,
  PaletteIcon,
  Panda,
  PointerIcon,
  PowerIcon,
  Rabbit,
  RadioTowerIcon,
  RainbowIcon,
  Rat,
  RotateCwIcon,
  SeparatorVerticalIcon,
  ShieldCheckIcon,
  Shrimp,
  Snail,
  SnailIcon,
  SparklesIcon,
  Squirrel,
  SunIcon,
  SwatchBook,
  Tally5Icon,
  TargetIcon,
  TimerIcon,
  ToggleLeftIcon,
  TrendingUpIcon,
  Turtle,
  VibrateIcon,
  Worm,
  ZapIcon,
  type LucideProps,
} from "lucide-react";

/**
 * Every icon a name can stand for. The names are data: a node's `icon` is
 * stored in the flow document and a collaborator's in their profile, so the
 * map is closed and listed here, and the bundle holds these icons only (a
 * lookup in the whole of `lucide-react` ships all of it).
 *
 * To use a new icon by name, add it here: {@link IconName} is derived from the
 * map, so a name that is missing does not compile, and `icon.test.ts` holds the
 * map to the node catalog, the collaborator icons and the stored-flow fixture.
 */
export const ICONS = {
  // Node icons: the `icon` of each node's defaults (`nodes/<node>/<node>.schema.ts`).
  AudioWaveformIcon,
  BellIcon,
  BicepsFlexedIcon,
  BotMessageSquareIcon,
  BracesIcon,
  CalculatorIcon,
  CircleArrowOutUpLeftIcon,
  CogIcon,
  CpuIcon,
  EraserIcon,
  EyeIcon,
  GaugeIcon,
  GitPullRequestClosedIcon,
  GridIcon,
  HashIcon,
  KeyboardIcon,
  KeyboardMusicIcon,
  LightbulbIcon,
  MagnetIcon,
  MonitorIcon,
  MoveUpIcon,
  Music4Icon,
  NfcIcon,
  NotebookIcon,
  PaletteIcon,
  PointerIcon,
  RadioTowerIcon,
  RainbowIcon,
  RotateCwIcon,
  SeparatorVerticalIcon,
  ShieldCheckIcon,
  SnailIcon,
  SunIcon,
  SwatchBook,
  Tally5Icon,
  TargetIcon,
  TimerIcon,
  ToggleLeftIcon,
  TrendingUpIcon,
  VibrateIcon,
  ZapIcon,
  // Node icons of earlier versions, which stored flow documents still name.
  Figma,
  MusicIcon,
  PowerIcon,
  SparklesIcon,
  // Collaborator icons: `COLLAB_ICONS` (`packages/api/src/routers/profile.ts`).
  Bird,
  Bug,
  Cat,
  Dog,
  Fish,
  Panda,
  Rabbit,
  Rat,
  Shrimp,
  Snail,
  Squirrel,
  Turtle,
  Worm,
};

export type IconName = keyof typeof ICONS;

/** Whether `name` is an icon of the map: a name that comes from stored data
 *  (a flow document, a profile) may be any string. */
export function isIconName(name: string): name is IconName {
  return Object.hasOwn(ICONS, name);
}

export function Icon(props: Props) {
  if (!isIconName(props.icon)) {
    console.warn(`Icon "${props.icon}" is not in the icon map (ui/icon.tsx)`);
    return <BadgeQuestionMarkIcon size={14} {...props} />;
  }

  const Component = ICONS[props.icon];

  return <Component size={14} {...props} />;
}

type Props = LucideProps & {
  icon: IconName;
};
