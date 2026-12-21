import { useEffect, useState, type ImgHTMLAttributes, type ReactNode } from 'react'

type SafeImageProps = Omit<ImgHTMLAttributes<HTMLImageElement>, 'src' | 'alt' | 'onError'> & {
  src?: string | null
  alt: string
  fallback: ReactNode
}

export default function SafeImage({ src, alt, fallback, ...props }: SafeImageProps) {
  const [failed, setFailed] = useState(false)

  useEffect(() => {
    setFailed(false)
  }, [src])

  if (!src || failed) {
    return <>{fallback}</>
  }

  return (
    <img
      {...props}
      src={src}
      alt={alt}
      onError={() => setFailed(true)}
    />
  )
}
