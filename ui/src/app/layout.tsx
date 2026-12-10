import type { Metadata, Viewport } from "next";
import { Geist, Geist_Mono, Inter } from "next/font/google";
import { Toaster } from "sonner";
import { TooltipProvider } from "@/components/ui/tooltip";
import "./globals.css";

const geistSans = Geist({ variable: "--font-geist-sans", subsets: ["latin"] });
const inter = Inter({ variable: "--font-inter", subsets: ["latin"] });
const geistMono = Geist_Mono({ variable: "--font-geist-mono", subsets: ["latin"] });

export const metadata: Metadata = {
  title: "GeminiCode",
  description: "A coding agent on your Gemini subscription",
};

export const viewport: Viewport = { themeColor: "#121215", colorScheme: "dark" };

export default function RootLayout({ children }: LayoutProps<"/">) {
  return (
    <html lang="en" className={`dark ${inter.variable} ${geistSans.variable} ${geistMono.variable} h-full antialiased`}>
      <body className="h-full font-sans">
        <TooltipProvider delay={400}>{children}</TooltipProvider>
        <Toaster theme="dark" position="bottom-right" toastOptions={{ className: "!bg-popover !border-white/10 !text-foreground" }} />
      </body>
    </html>
  );
}
