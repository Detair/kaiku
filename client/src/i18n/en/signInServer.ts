/** The desktop app's question for the server address (sign-in page). */
export const signInServer = {
  "signInServer.label": "Server address",
  "signInServer.hint": "The address you open in the browser to use Kaiku. Ask whoever runs the server.",
  "signInServer.placeholder": "chat.example.com",
  "signInServer.connect": "Connect",
  "signInServer.connecting": "Connecting...",
  "signInServer.current": "Server: {{host}}",
  "signInServer.change": "Change",
  "signInServer.blank": "Enter the address of your Kaiku server.",
  "signInServer.notSecure": "Kaiku only connects over https://.",
  "signInServer.malformed": "This is not a valid address. Example: chat.example.com",
  "signInServer.unreachable": "No Kaiku server answered at this address. Check the address and your connection.",
} as const;
