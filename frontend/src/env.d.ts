/// <reference types="vite/client" />

export type PluginThemeName = 'light' | 'dark'

export interface PluginManagementRequest {
  method: 'GET' | 'HEAD' | 'POST' | 'PUT' | 'PATCH' | 'DELETE'
  path: string
  query?: string
  contentType?: string
  body?: string | ArrayBuffer | ArrayBufferView
}

export interface PluginManagementReply {
  status: number
  contentType: string
  body: ArrayBuffer
}

export interface CodexProxyPluginBridge {
  readonly version: 2
  readonly theme: PluginThemeName
  request(input: PluginManagementRequest): Promise<PluginManagementReply>
  resourceUrl(path: string): string
  openExternal?: (url: string) => Promise<void>
}

declare global {
  interface Window {
    readonly codexProxyPlugin?: CodexProxyPluginBridge
  }
}

export {}
