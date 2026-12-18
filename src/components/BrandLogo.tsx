interface BrandLogoProps {
  size?: number;
  className?: string;
}

/** DingTalkMate 品牌 Logo（M1：钉钉蓝扁平双气泡 + 三羽飞翼闪电） */
export function BrandLogo({ size = 24, className }: BrandLogoProps) {
  return (
    <svg
      xmlns="http://www.w3.org/2000/svg"
      viewBox="64 64 896 896"
      width={size}
      height={size}
      fill="none"
      className={className}
      aria-hidden="true"
    >
      <rect x="64" y="64" width="896" height="896" rx="208" fill="#1684FF" />
      <rect x="204" y="232" width="444" height="332" rx="92" fill="#7CC4FF" />
      <path
        d="M352 464C352 413.2 393.2 372 444 372H724C774.8 372 816 413.2 816 464V624C816 674.8 774.8 716 724 716H740V780C740 795.5 722.6 804.7 709.8 795.9L592 716H444C393.2 716 352 674.8 352 624V464Z"
        fill="#ffffff"
      />
      <g transform="translate(454 408) scale(2.8)">
        <path
          d="M16 14 C36 22 60 31 78 40 C86 44 87 51 82 58 L69 73 L82 73 L57 96 L62 78 L47 78 L53 63 C42 66 31 61 27 52 C34 52 42 51 49 48 C34 49 23 44 20 34 C29 36 39 37 49 36 C32 34 20 27 16 14 Z"
          fill="#1684FF"
        />
      </g>
    </svg>
  );
}
